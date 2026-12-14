use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use crate::model::{Campaign, Dungeon};

/// Current save file format version. Increment when the data model changes.
const CURRENT_VERSION: u32 = 12;

/// Borrowed versioned save file envelope for zero-DOM serialization.
#[derive(serde::Serialize)]
struct SaveFileRef<'a> {
    version: u32,
    campaign: &'a Campaign,
}

/// Write `contents` to `path` atomically via a sibling temporary file + rename,
/// so a crash or disk-full error never truncates an existing file.
pub(crate) fn atomic_write_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    atomic_write_impl(path, contents, false)
}

/// Like [`atomic_write_file`], but creates the file with owner-only permissions (`0o600` on Unix)
/// for credential/token files.
pub(crate) fn atomic_write_private_file(path: &Path, contents: &[u8]) -> Result<(), String> {
    atomic_write_impl(path, contents, true)
}

fn atomic_write_impl(path: &Path, contents: &[u8], private: bool) -> Result<(), String> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp_path = parent.join(format!(".{}.{}.tmp", file_name, uuid::Uuid::new_v4()));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        let mut f = opts.open(&tmp_path)?;
        f.write_all(contents)?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.to_string());
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e.to_string());
    }
    Ok(())
}

/// Serialize a campaign into a versioned JSON string.
fn serialize_versioned(campaign: &Campaign) -> Result<String, String> {
    let save_file = SaveFileRef {
        version: CURRENT_VERSION,
        campaign,
    };
    serde_json::to_string_pretty(&save_file).map_err(|e| e.to_string())
}

/// Public entry point for deserializing campaign JSON (used by cloud sync).
pub fn deserialize_campaign_json(json: &str) -> Result<Campaign, String> {
    deserialize_versioned(json)
}

/// Serialize a campaign to JSON (used by cloud sync).
pub fn serialize_campaign_json(campaign: &Campaign) -> Result<String, String> {
    serialize_versioned(campaign)
}

/// Deserialize a campaign from JSON, handling all format versions:
/// - Version 0: legacy unversioned single dungeon (raw JSON is the dungeon)
/// - Version 1: versioned single dungeon ({ version, dungeon })
/// - Version 2+: campaign format ({ version, campaign })
fn deserialize_versioned(json: &str) -> Result<Campaign, String> {
    let mut campaign = parse_versioned(json)?;
    if campaign.maps.is_empty() {
        return Err("Save file campaign contains no maps".to_string());
    }
    if campaign.active_map >= campaign.maps.len() {
        campaign.active_map = campaign.maps.len() - 1;
    }
    // Older versions left deleted rooms in their groups
    for map in &mut campaign.maps {
        map.graph.prune_groups();
    }
    Ok(campaign)
}

fn parse_versioned(json: &str) -> Result<Campaign, String> {
    let raw: serde_json::Value = serde_json::from_str(json).map_err(|e| e.to_string())?;

    if let Some(version_u64) = raw.get("version").and_then(|v| v.as_u64()) {
        let version = u32::try_from(version_u64).map_err(|_| {
            format!(
                "Save file version {} is newer than this application supports (max: {})",
                version_u64, CURRENT_VERSION
            )
        })?;
        if version >= 2 {
            // Campaign format
            let campaign_value = raw.get("campaign")
                .ok_or("Save file missing 'campaign' field")?;
            load_campaign(version, campaign_value)
        } else {
            // Legacy dungeon format (version 1)
            let dungeon_value = raw.get("dungeon")
                .ok_or("Save file missing 'dungeon' field")?;
            let dungeon = load_dungeon(version, dungeon_value)?;
            Ok(Campaign::from_dungeon(dungeon))
        }
    } else {
        // Legacy format (pre-versioning, version 0): the JSON is the dungeon directly
        let dungeon = load_dungeon(0, &raw)?;
        Ok(Campaign::from_dungeon(dungeon))
    }
}

/// Load a dungeon from a JSON value using the appropriate adaptor for the given version.
fn load_dungeon(version: u32, value: &serde_json::Value) -> Result<Dungeon, String> {
    match version {
        0 | 1 => serde_json::from_value(value.clone()).map_err(|e| e.to_string()),
        v => Err(format!(
            "Save file version {} is newer than this application supports (max: {})",
            v, CURRENT_VERSION
        )),
    }
}

/// Load a campaign from a JSON value.
fn load_campaign(version: u32, value: &serde_json::Value) -> Result<Campaign, String> {
    match version {
        // v2 → v3: added parent_room_id + containment_padding to RoomGroup (both #[serde(default)])
        // v3 → v4: added Dungeon.tokens (#[serde(default)])
        // v4 → v5: decor cover, light pos/dim/carrier, PC sense ranges, session share flags (all defaults)
        // v5 → v6: added Dungeon.id (generated on load) for binding session notes to maps
        // v6 → v7: added Connection.overlap_walls (#[serde(default)] = Both)
        // v7 → v8: added RoomLayout.rotation (default 0) and Connection.corridor_angle (default Orthogonal)
        // v8 → v9: added CorridorSegment.angle, the setting it was routed with (default Orthogonal)
        // v9 → v10: decor lighting — Campaign.decor_lighting (default: braziers and fireplaces),
        //           Dungeon.decor_lighting (None) and RoomDecor.light (Default); floors at the
        //           table — MapToken.floor (None: the room's), SessionState.current_floor (None)
        //           and SessionState.ghost_lower_floors (true)
        // v10 → v11: outdoor maps — Theme.ground (Rock), Dungeon.feet_per_square (5),
        //           Room.walls replacing open_walls (bools read as Open/Wall),
        //           Room.links_to_map (None), ElevationSection.organic (false); new decor,
        //           terrain and Path connection variants; campfires light by default
        // v11 → v12: hex maps — Dungeon.hex_map (absent: not a hex map); since then also
        //           Hex.sheep (0) and HexMap.explored (empty: what was revealed reads as
        //           observed)
        2 | 3 | 4 | 5 | 6 | 7 | 8 | 9 | 10 | 11 | 12 => {
            let mut campaign: Campaign = serde_json::from_value(value.clone()).map_err(|e| e.to_string())?;
            if version < 11 {
                // Campfires are new, so no campaign has a setting for them yet
                campaign.decor_lighting.by_type
                    .entry(crate::model::DecorType::Campfire)
                    .or_insert(crate::model::DecorLight::TORCH);
            }
            Ok(campaign)
        }
        v => Err(format!(
            "Save file version {} is newer than this application supports (max: {})",
            v, CURRENT_VERSION
        )),
    }
}

pub enum FileOpResult {
    Saved(Result<PathBuf, String>),
    Loaded(Result<(Campaign, PathBuf), String>),
    ExportedPng(Result<(), String>),
    ExportedEncounters(Result<(), String>),
    ImportedEncounters(Result<EncounterImportData, String>),
    ExportedCreatures(Result<(), String>),
    ImportedCreatures(Result<Vec<crate::model::monster::CustomMonster>, String>),
    ImportedMap(Result<Campaign, String>),
    Cancelled,
}

/// Data bundle for encounter export/import.
/// Includes encounters and any custom monsters they reference.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct EncounterExportData {
    pub encounters: Vec<crate::model::Encounter>,
    pub custom_monsters: Vec<crate::model::monster::CustomMonster>,
}

/// Result of importing encounters — needs room remapping by the caller.
pub struct EncounterImportData {
    pub encounters: Vec<crate::model::Encounter>,
    pub custom_monsters: Vec<crate::model::monster::CustomMonster>,
}

/// Export data for custom creatures.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct CreatureExportData {
    pub custom_monsters: Vec<crate::model::monster::CustomMonster>,
}

/// Load and parse a campaign directly from a file path on disk.
pub fn load_campaign_from_path(path: &Path) -> Result<Campaign, String> {
    let json = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    deserialize_versioned(&json)
}

/// Save a campaign directly to a file path on disk atomically.
pub fn save_campaign_to_path_sync(campaign: &Campaign, path: &Path) -> Result<(), String> {
    let json = serialize_versioned(campaign)?;
    atomic_write_file(path, json.as_bytes())
}

/// Save a campaign directly to a known file path (no dialog).
/// Returns a receiver that will produce the result. The campaign is cloned and
/// serialized on the background thread: cloning is a fraction of the cost of
/// serializing a large campaign, which would otherwise stall every autosave.
pub fn save_campaign_to_path(campaign: &Campaign, path: PathBuf) -> mpsc::Receiver<FileOpResult> {
    let (tx, rx) = mpsc::channel();
    let campaign = campaign.clone();
    std::thread::spawn(move || {
        let result = save_campaign_to_path_sync(&campaign, &path).map(|_| path);
        let _ = tx.send(FileOpResult::Saved(result));
    });
    rx
}

/// Show a file dialog (built by `dialog`) on a background thread. `act` handles the
/// chosen path and gives the result to send; closing the dialog sends `Cancelled`.
fn with_dialog(
    dialog: impl FnOnce() -> rfd::AsyncFileDialog + Send + 'static,
    save: bool,
    act: impl FnOnce(PathBuf) -> FileOpResult + Send + 'static,
) -> mpsc::Receiver<FileOpResult> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let dialog = dialog();
        let file = if save { pollster::block_on(dialog.save_file()) } else { pollster::block_on(dialog.pick_file()) };
        let result = match file {
            Some(file) => act(file.path().to_path_buf()),
            None => FileOpResult::Cancelled,
        };
        let _ = tx.send(result);
    });
    rx
}

fn write_file(path: &PathBuf, contents: &str) -> Result<(), String> {
    atomic_write_file(path, contents.as_bytes())
}

fn read_json<T: serde::de::DeserializeOwned>(path: &PathBuf) -> Result<T, String> {
    let json = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    serde_json::from_str(&json).map_err(|e| e.to_string())
}

/// Ask where to save the campaign, then write it (serialized on the background thread).
pub fn save_campaign_async(campaign: &Campaign) -> mpsc::Receiver<FileOpResult> {
    let campaign = campaign.clone();
    let name = campaign.name.clone();
    with_dialog(
        move || rfd::AsyncFileDialog::new()
            .set_title("Save Campaign")
            .add_filter("Dungeon File", &["dungeon"])
            .set_file_name(format!("{}.dungeon", name)),
        true,
        move |path| FileOpResult::Saved(
            serialize_versioned(&campaign).and_then(|json| write_file(&path, &json)).map(|_| path),
        ),
    )
}

/// Ask which campaign to open, then load it.
pub fn load_campaign_async() -> mpsc::Receiver<FileOpResult> {
    with_dialog(
        || rfd::AsyncFileDialog::new().set_title("Open Dungeon").add_filter("Dungeon File", &["dungeon"]),
        false,
        |path| FileOpResult::Loaded(load_campaign_from_path(&path).map(|c| (c, path))),
    )
}

/// Open a file dialog to import a map from another .dungeon file.
/// Returns the loaded campaign so the caller can pick which map(s) to import.
pub fn import_map_async() -> mpsc::Receiver<FileOpResult> {
    with_dialog(
        || rfd::AsyncFileDialog::new().set_title("Import Map From...").add_filter("Dungeon File", &["dungeon"]),
        false,
        |path| FileOpResult::ImportedMap(
            std::fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|json| deserialize_versioned(&json)),
        ),
    )
}

/// Ask where to export the map image, then render and write it.
pub fn export_png_async(dungeon: &Dungeon, dm_mode: bool) -> mpsc::Receiver<FileOpResult> {
    let dungeon = dungeon.clone();
    with_dialog(
        move || rfd::AsyncFileDialog::new()
            .set_title(if dm_mode { "Export DM Map" } else { "Export Player Map" })
            .add_filter("PNG Image", &["png"]),
        true,
        move |path| FileOpResult::ExportedPng(crate::io::export::export_png(&dungeon, &path, dm_mode, 2)),
    )
}

/// Export selected encounters (and their referenced custom monsters) to a JSON file.
pub fn export_encounters_async(
    encounters: &[crate::model::Encounter],
    custom_monsters: &[crate::model::monster::CustomMonster],
) -> mpsc::Receiver<FileOpResult> {
    let referenced_ids: std::collections::HashSet<String> = encounters.iter()
        .flat_map(|e| e.monsters.iter())
        .filter_map(|em| match &em.monster_ref {
            crate::model::monster::MonsterRef::Custom { id }
            | crate::model::monster::MonsterRef::Merged { id } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let data = EncounterExportData {
        encounters: encounters.to_vec(),
        custom_monsters: custom_monsters.iter()
            .filter(|cm| referenced_ids.contains(&cm.id))
            .cloned()
            .collect(),
    };
    with_dialog(
        || rfd::AsyncFileDialog::new()
            .set_title("Export Encounters")
            .add_filter("Encounter JSON", &["json"])
            .set_file_name("encounters.json"),
        true,
        move |path| FileOpResult::ExportedEncounters(
            serde_json::to_string_pretty(&data).map_err(|e| e.to_string()).and_then(|json| write_file(&path, &json)),
        ),
    )
}

/// Import encounters from a JSON file.
pub fn import_encounters_async() -> mpsc::Receiver<FileOpResult> {
    with_dialog(
        || rfd::AsyncFileDialog::new().set_title("Import Encounters").add_filter("Encounter JSON", &["json"]),
        false,
        |path| FileOpResult::ImportedEncounters(read_json::<EncounterExportData>(&path).map(|data| EncounterImportData {
            encounters: data.encounters,
            custom_monsters: data.custom_monsters,
        })),
    )
}

/// Export custom creatures to a JSON file.
pub fn export_creatures_async(
    custom_monsters: &[crate::model::monster::CustomMonster],
) -> mpsc::Receiver<FileOpResult> {
    let data = CreatureExportData {
        custom_monsters: custom_monsters.to_vec(),
    };
    with_dialog(
        || rfd::AsyncFileDialog::new()
            .set_title("Export Creatures")
            .add_filter("Creature JSON", &["json"])
            .set_file_name("creatures.json"),
        true,
        move |path| FileOpResult::ExportedCreatures(
            serde_json::to_string_pretty(&data).map_err(|e| e.to_string()).and_then(|json| write_file(&path, &json)),
        ),
    )
}

/// Import custom creatures from a JSON file.
pub fn import_creatures_async() -> mpsc::Receiver<FileOpResult> {
    with_dialog(
        || rfd::AsyncFileDialog::new().set_title("Import Creatures").add_filter("Creature JSON", &["json"]),
        false,
        |path| FileOpResult::ImportedCreatures(read_json::<CreatureExportData>(&path).map(|data| data.custom_monsters)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rotation_and_corridor_angle_round_trip() {
        use crate::model::*;
        let mut campaign = Campaign::new("Turned".into());
        let map = &mut campaign.maps[0];
        let (a, b) = (Room::new("A".into()), Room::new("B".into()));
        let (aid, bid) = (a.id.clone(), b.id.clone());
        map.graph.add_room(a);
        map.graph.add_room(b);
        let mut conn = Connection::new(ConnectionType::Door);
        conn.corridor_angle = CorridorAngle::Any;
        map.graph.add_connection(aid.clone(), bid, conn);
        let mut layout = SpatialLayout::new();
        layout.rooms.push(RoomLayout { room_id: aid, x: 1, y: 2, width: 3, height: 4, violations: Vec::new(), wall_openings: Vec::new(), rotation: 37.5 });
        map.layout = Some(layout);
        let loaded = deserialize_versioned(&serialize_versioned(&campaign).unwrap()).unwrap();
        assert_eq!(loaded.maps[0].layout.as_ref().unwrap().rooms[0].rotation, 37.5);
        assert_eq!(loaded.maps[0].graph.connections[0].connection.corridor_angle, CorridorAngle::Any);
        // Files from before v8 load unrotated and orthogonal
        let v7 = r#"{"version":7,"campaign":{"name":"Old","maps":[{"name":"M","graph":{"rooms":[],"connections":[],"graph_positions":{}},"layout":{"rooms":[{"room_id":"r","x":0,"y":0,"width":2,"height":2}],"corridors":[],"bounds":[]}}]}}"#;
        let old = deserialize_versioned(v7).unwrap();
        assert_eq!(old.maps[0].layout.as_ref().unwrap().rooms[0].rotation, 0.0);
        // Pre-v9 corridors count as routed orthogonally
        let v8 = r#"{"version":8,"campaign":{"name":"Old","maps":[{"name":"M","graph":{"rooms":[],"connections":[],"graph_positions":{}},"layout":{"rooms":[],"corridors":[{"connection_id":"c","waypoints":[{"x":0,"y":0},{"x":3,"y":0}],"width":2}],"bounds":[]}}]}}"#;
        let old = deserialize_versioned(v8).unwrap();
        assert_eq!(old.maps[0].layout.as_ref().unwrap().corridors[0].angle, CorridorAngle::Orthogonal);
    }

    #[test]
    fn hex_maps_round_trip() {
        use crate::model::*;
        let mut campaign = Campaign::new("Floor 7".into());
        let mut hex = Dungeon::new_hex("The Long Fold".into(), 3, HexTerrain::Grassland);
        let map = hex.hex_map.as_mut().unwrap();
        let fold = map.hex_mut(HexCoord::new(0, 0)).unwrap();
        fold.feature = Some(HexFeature::Fold);
        fold.battle_map = Some(campaign.maps[0].id.clone());
        map.paths.push(HexPath::through(HexPathKind::River, &[HexCoord::new(-3, 1), HexCoord::new(3, -2)]));
        map.move_party(HexCoord::new(3, 0));
        campaign.maps.push(hex);
        let loaded = deserialize_versioned(&serialize_versioned(&campaign).unwrap()).unwrap();
        assert!(loaded.maps[0].hex_map.is_none(), "ordinary maps stay ordinary");
        let map = loaded.maps[1].hex_map.as_ref().unwrap();
        assert_eq!(map.hexes.len(), 37);
        assert_eq!(map.hex(HexCoord::new(0, 0)).unwrap().battle_map.as_deref(), Some(campaign.maps[0].id.as_str()));
        assert_eq!(map.paths[0].hexes, campaign.maps[1].hex_map.as_ref().unwrap().paths[0].hexes);
        assert_eq!(map.party, Some(HexCoord::new(3, 0)));
        assert_eq!(map.revealed.len(), 4);
    }

    #[test]
    fn test_save_to_path_writes_loadable_file() {
        let mut campaign = Campaign::new("Saved".into());
        campaign.maps[0].name = "Only Map".into();
        let path = std::env::temp_dir().join(format!("dm-save-test-{}.dungeon", uuid::Uuid::new_v4()));
        let rx = save_campaign_to_path(&campaign, path.clone());
        match rx.recv().unwrap() {
            FileOpResult::Saved(Ok(p)) => assert_eq!(p, path),
            _ => panic!("save failed"),
        }
        let loaded = deserialize_versioned(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.name, "Saved");
        assert_eq!(loaded.maps[0].name, "Only Map");
    }

    #[test]
    fn test_load_legacy_unversioned() {
        let json = r#"{"name":"Test Dungeon","graph":{"rooms":[],"connections":[],"graph_positions":{}}}"#;
        let campaign = deserialize_versioned(json).unwrap();
        assert_eq!(campaign.maps.len(), 1);
        assert_eq!(campaign.maps[0].name, "Test Dungeon");
        assert_eq!(campaign.name, "Test Dungeon");
    }

    #[test]
    fn test_load_version_1() {
        let json = r#"{"version":1,"dungeon":{"name":"V1 Map","graph":{"rooms":[],"connections":[],"graph_positions":{}},"party":[{"id":"pc1","name":"Gandalf","class":"Wizard","ac":12,"max_hp":40,"current_hp":40,"initiative_modifier":2,"passive_perception":14}]}}"#;
        let campaign = deserialize_versioned(json).unwrap();
        assert_eq!(campaign.maps.len(), 1);
        assert_eq!(campaign.maps[0].name, "V1 Map");
        assert_eq!(campaign.party.len(), 1);
        assert_eq!(campaign.party[0].name, "Gandalf");
        assert!(campaign.maps[0].party.is_empty());
    }

    #[test]
    fn test_roundtrip_campaign() {
        let mut campaign = Campaign::new("Test Campaign".to_string());
        campaign.maps[0].name = "First Map".to_string();
        campaign.maps.push(Dungeon::new("Second Map".to_string()));
        campaign.party.push(crate::model::PlayerCharacter::new("Fighter".to_string()));

        let json = serialize_versioned(&campaign).unwrap();
        let loaded = deserialize_versioned(&json).unwrap();

        assert_eq!(loaded.name, "Test Campaign");
        assert_eq!(loaded.maps.len(), 2);
        assert_eq!(loaded.maps[0].name, "First Map");
        assert_eq!(loaded.maps[1].name, "Second Map");
        assert_eq!(loaded.party.len(), 1);
        assert_eq!(loaded.party[0].name, "Fighter");
    }

    #[test]
    fn test_version_4_tokens_roundtrip_and_v3_loads() {
        use crate::model::{MapToken, MonsterInstanceId, TokenKind};
        let mut campaign = Campaign::new("Tokens".to_string());
        campaign.maps[0].tokens.push(MapToken {
            kind: TokenKind::Monster(MonsterInstanceId { encounter_id: "e".into(), monster_index: 0, instance: 1 }),
            x: 3.5,
            y: 4.5,
            floor: None,
        });
        campaign.maps[0].tokens.push(MapToken { kind: TokenKind::Player("pc1".into()), x: 1.5, y: 1.5, floor: None });

        let json = serialize_versioned(&campaign).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(raw["version"], CURRENT_VERSION);
        let loaded = deserialize_versioned(&json).unwrap();
        assert_eq!(loaded.maps[0].tokens.len(), 2);
        assert_eq!(loaded.maps[0].tokens[0].x, 3.5);
        assert!(matches!(loaded.maps[0].tokens[1].kind, TokenKind::Player(ref id) if id == "pc1"));

        // A v3 file has no tokens field and still loads
        let v3 = r#"{"version":3,"campaign":{"name":"Old","maps":[{"name":"M","graph":{"rooms":[],"connections":[],"graph_positions":{}}}]}}"#;
        let old = deserialize_versioned(v3).unwrap();
        assert!(old.maps[0].tokens.is_empty());
    }

    #[test]
    fn test_version_11_outdoor_maps_roundtrip_and_v10_loads() {
        use crate::model::{DecorLight, DecorType, Ground, Room, WallKind};
        let mut campaign = Campaign::new("Moor".to_string());
        let map = &mut campaign.maps[0];
        map.theme.ground = Ground::Grass;
        map.feet_per_square = 30;
        let mut pen = Room::new("Pen".to_string());
        pen.walls.north = WallKind::StoneWall;
        pen.walls.east = WallKind::Hedge;
        pen.links_to_map = Some("pens-map".into());
        map.graph.add_room(pen);

        let json = serialize_versioned(&campaign).unwrap();
        let loaded = deserialize_versioned(&json).unwrap();
        let map = &loaded.maps[0];
        assert_eq!((map.theme.ground, map.feet_per_square), (Ground::Grass, 30));
        let pen = &map.graph.rooms[0];
        assert_eq!((pen.walls.north, pen.walls.east, pen.walls.south), (WallKind::StoneWall, WallKind::Hedge, WallKind::Wall));
        assert_eq!(pen.links_to_map.as_deref(), Some("pens-map"));

        // A v10 file: open walls as bools, no ground or scale, and a campaign whose
        // decor lighting was saved before campfires existed
        let mut v10: serde_json::Value = serde_json::from_str(&json).unwrap();
        v10["version"] = serde_json::json!(10);
        let m = v10["campaign"]["maps"][0].as_object_mut().unwrap();
        m.remove("feet_per_square");
        m.get_mut("theme").unwrap().as_object_mut().unwrap().remove("ground");
        let room = v10["campaign"]["maps"][0]["graph"]["rooms"][0].as_object_mut().unwrap();
        room.remove("walls");
        room.remove("links_to_map");
        room.insert("open_walls".into(), serde_json::json!({ "north": true, "south": false, "east": false, "west": true }));
        v10["campaign"]["decor_lighting"]["by_type"].as_object_mut().unwrap().remove("Campfire");
        let old = deserialize_versioned(&v10.to_string()).unwrap();
        let map = &old.maps[0];
        assert_eq!((map.theme.ground, map.feet_per_square), (Ground::Rock, 5));
        let w = map.graph.rooms[0].walls;
        assert_eq!((w.north, w.south, w.west), (WallKind::Open, WallKind::Wall, WallKind::Open));
        assert_eq!(old.decor_lighting.by_type.get(&DecorType::Campfire), Some(&DecorLight::TORCH), "campfires light in older campaigns too");
    }

    #[test]
    fn test_version_10_decor_lighting_roundtrip_and_v9_loads() {
        use crate::model::{DecorLight, DecorLightSetting, DecorLighting, DecorType, Room, RoomDecor};
        let mut campaign = Campaign::new("Ten".to_string());
        let candles = DecorLight { bright: 1.0, dim: 2.0, color: [255, 220, 160] };
        campaign.decor_lighting.by_type.insert(DecorType::Altar, candles);
        campaign.maps.push(crate::model::Dungeon::new("Dark".into()));
        campaign.maps[1].decor_lighting = Some(DecorLighting { enabled: false, ..DecorLighting::default() });
        let mut room = Room::new("Hall".to_string());
        let mut brazier = RoomDecor::new(DecorType::Brazier, 1.0, 1.0);
        brazier.light = DecorLightSetting::Off;
        room.decor.push(brazier);
        campaign.maps[0].graph.add_room(room);

        let json = serialize_versioned(&campaign).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(raw["campaign"]["maps"][0].get("campaign_decor_lighting").is_none(), "saved once, on the campaign");
        let loaded = deserialize_versioned(&json).unwrap();
        assert_eq!(loaded.decor_lighting.by_type.get(&DecorType::Altar), Some(&candles));
        assert_eq!(loaded.maps[0].decor_lighting, None, "the first map follows the campaign");
        assert!(!loaded.maps[1].decor_lighting.as_ref().unwrap().enabled, "the second has its own, switched off");
        assert_eq!(loaded.maps[0].graph.rooms[0].decor[0].light, DecorLightSetting::Off);

        // A v9 file has none of it: braziers and fireplaces light by default
        let mut v9: serde_json::Value = serde_json::from_str(&json).unwrap();
        v9["version"] = serde_json::json!(9);
        v9["campaign"].as_object_mut().unwrap().remove("decor_lighting");
        for map in v9["campaign"]["maps"].as_array_mut().unwrap() {
            map.as_object_mut().unwrap().remove("decor_lighting");
        }
        v9["campaign"]["maps"][0]["graph"]["rooms"][0]["decor"][0].as_object_mut().unwrap().remove("light");
        let old = deserialize_versioned(&v9.to_string()).unwrap();
        assert_eq!(old.decor_lighting, DecorLighting::default());
        assert_eq!(old.maps[1].decor_lighting, None);
        assert_eq!(old.maps[0].graph.rooms[0].decor[0].light, DecorLightSetting::Default);
    }

    #[test]
    fn test_version_5_cover_lights_senses_roundtrip_and_v4_loads() {
        use crate::model::{CoverKind, DecorType, LightSource, Room, RoomDecor, TokenKind};
        let mut campaign = Campaign::new("Five".to_string());
        let mut room = Room::new("Hall".to_string());
        let mut decor = RoomDecor::new(DecorType::Table, 1.0, 1.0);
        decor.cover = Some(CoverKind::Full);
        room.decor.push(decor);
        let room_id = room.id.clone();
        campaign.maps[0].graph.add_room(room);
        campaign.maps[0].light_sources.push(LightSource {
            id: "l".into(), room_id, radius: 4.0, intensity: 1.0, color: [255, 200, 100],
            pos: Some((3.5, 4.5)), dim_radius: Some(8.0), carrier: Some(TokenKind::Player("pc1".into())),
        });
        let mut pc = crate::model::PlayerCharacter::new("Ann".to_string());
        pc.senses.darkvision = true;
        pc.senses.darkvision_ft = 120;
        campaign.party.push(pc);
        campaign.maps[0].session.show_cover_player = true;

        let json = serialize_versioned(&campaign).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(raw["version"], CURRENT_VERSION);
        let loaded = deserialize_versioned(&json).unwrap();
        assert_eq!(loaded.maps[0].graph.rooms[0].decor[0].cover, Some(CoverKind::Full));
        assert_eq!(loaded.maps[0].light_sources[0].pos, Some((3.5, 4.5)));
        assert_eq!(loaded.maps[0].light_sources[0].dim_radius, Some(8.0));
        assert!(matches!(loaded.maps[0].light_sources[0].carrier, Some(TokenKind::Player(ref p)) if p == "pc1"));
        assert_eq!(loaded.party[0].senses.darkvision_ft, 120);
        assert!(loaded.maps[0].session.show_cover_player);
        assert!(loaded.maps[0].session.show_light_player, "defaults to sharing light");

        // A v4 file (no cover / pos / ranges) still loads with defaults: take the v5
        // JSON and strip every field this version added.
        let mut v4: serde_json::Value = serde_json::from_str(&json).unwrap();
        v4["version"] = serde_json::json!(4);
        let map = &mut v4["campaign"]["maps"][0];
        map["graph"]["rooms"][0]["decor"][0]["decor_type"] = serde_json::json!("Pillar");
        map["graph"]["rooms"][0]["decor"][0].as_object_mut().unwrap().remove("cover");
        let light = map["light_sources"][0].as_object_mut().unwrap();
        light.remove("pos"); light.remove("dim_radius"); light.remove("carrier");
        light.insert("radius".into(), serde_json::json!(5.0));
        let session = map["session"].as_object_mut().unwrap();
        for k in ["show_light_player", "show_vision_player", "show_cover_player", "dm_show_light"] { session.remove(k); }
        let senses = v4["campaign"]["party"][0]["senses"].as_object_mut().unwrap();
        senses.remove("darkvision_ft"); senses.remove("blindsight_ft"); senses.remove("tremorsense_ft");
        let old = deserialize_versioned(&v4.to_string()).unwrap();
        let d = &old.maps[0].graph.rooms[0].decor[0];
        assert_eq!(d.cover, None);
        assert_eq!(d.cover_kind(), CoverKind::Full);
        assert_eq!(old.maps[0].light_sources[0].pos, None);
        assert_eq!(old.maps[0].light_sources[0].dim_radius(), 10.0);
        assert_eq!(old.party[0].senses.darkvision_ft, 60);
    }

    #[test]
    fn test_unsupported_version() {
        let json = r#"{"version":999,"campaign":{}}"#;
        let result = deserialize_versioned(json);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("newer than this application supports"));
    }

    #[test]
    fn test_version_6_map_ids_roundtrip_and_v5_loads() {
        let mut campaign = Campaign::new("Six".to_string());
        campaign.maps.push(Dungeon::new("Second".to_string()));
        let ids: Vec<String> = campaign.maps.iter().map(|m| m.id.clone()).collect();
        assert!(ids.iter().all(|id| !id.is_empty()), "every map gets an id");
        assert_ne!(ids[0], ids[1], "map ids are distinct");

        let json = serialize_versioned(&campaign).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(raw["version"], CURRENT_VERSION);
        let loaded = deserialize_versioned(&json).unwrap();
        assert_eq!(loaded.maps[0].id, ids[0]);
        assert_eq!(loaded.maps[1].id, ids[1]);

        // A v5 file has no map ids; loading generates fresh, distinct ones.
        let mut v5: serde_json::Value = serde_json::from_str(&json).unwrap();
        v5["version"] = serde_json::json!(5);
        for map in v5["campaign"]["maps"].as_array_mut().unwrap() {
            map.as_object_mut().unwrap().remove("id");
        }
        let old = deserialize_versioned(&v5.to_string()).unwrap();
        assert!(!old.maps[0].id.is_empty());
        assert_ne!(old.maps[0].id, old.maps[1].id);
    }

    #[test]
    fn test_legacy_room_notes_field_still_round_trips() {
        // Room.notes was renamed to note_excerpt in v6 but keeps its wire name so
        // older saves keep loading; the note vault migrates the text out on load.
        let v5 = r#"{"version":5,"campaign":{"name":"Old","maps":[{"name":"M","graph":{"rooms":[{"id":"r1","label":"Hall","tags":[],"notes":"The dais is cracked.","size_hint":"Medium"}],"connections":[],"graph_positions":{}}}]}}"#;
        let loaded = deserialize_versioned(v5).unwrap();
        assert_eq!(loaded.maps[0].graph.rooms[0].note_excerpt, "The dais is cracked.");

        let json = serialize_versioned(&loaded).unwrap();
        let raw: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(raw["campaign"]["maps"][0]["graph"]["rooms"][0]["notes"], "The dais is cracked.");
    }
}

