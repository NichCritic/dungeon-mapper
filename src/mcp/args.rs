//! Shared MCP tool schema helpers, typed argument parsers, and entity resolvers.
//!
//! Centralizing argument validation and resolution here enforces two boundaries:
//! - Room-only tools (`resolve_room`) cannot accidentally mutate hex maps.
//! - Encounter tools (`resolve_encounter_home`) explicitly support both dungeon rooms
//!   and hex/random-table homes.

use std::fmt::Debug;

use serde_json::{json, Value};

use super::hex;
use crate::model::{
    Campaign, CoverKind, DecorLight, DecorLightSetting, Dungeon, FloorAssignment, Room, RoomTag,
};

pub(super) const COVER_KINDS: [CoverKind; 4] = [
    CoverKind::None,
    CoverKind::Half,
    CoverKind::ThreeQuarters,
    CoverKind::Full,
];

pub(super) const TAGS: [RoomTag; 7] = [
    RoomTag::Entrance,
    RoomTag::Boss,
    RoomTag::Trap,
    RoomTag::Treasure,
    RoomTag::Optional,
    RoomTag::Secret,
    RoomTag::Rest,
];

pub(super) fn names<T: Debug>(all: &[T]) -> Vec<String> {
    all.iter().map(|v| format!("{:?}", v)).collect()
}

pub(super) fn tool(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
    })
}

pub(super) fn req_str<'v>(args: &'v Value, key: &str) -> Result<&'v str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("Missing '{}'", key))
}

pub(super) fn opt_str<'v>(args: &'v Value, key: &str) -> Option<&'v str> {
    args.get(key).and_then(Value::as_str)
}

pub(super) fn opt_f32(args: &Value, key: &str) -> Result<Option<f32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .map(Some)
            .ok_or_else(|| format!("'{}' must be a finite number", key)),
    }
}

pub(super) fn opt_u32(args: &Value, key: &str) -> Result<Option<u32>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .filter(|n| *n >= 1 && *n <= 200)
            .map(|n| Some(n as u32))
            .ok_or_else(|| format!("'{}' must be a whole number from 1 to 200", key)),
    }
}

pub(super) fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>, String> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| format!("'{}' must be true or false", key)),
    }
}

/// Match an enum by name, ignoring case, spaces, dashes and underscores.
pub(super) fn parse_enum<T: Copy + Debug>(all: &[T], s: &str, what: &str) -> Result<T, String> {
    let squash = |s: &str| {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase()
    };
    let want = squash(s);
    all.iter()
        .copied()
        .find(|v| squash(&format!("{:?}", v)) == want)
        .ok_or_else(|| format!("Unknown {} '{}'. One of: {}", what, s, names(all).join(", ")))
}

/// Parse an RGB color triple `[r, g, b]`.
pub(super) fn parse_color(v: &Value) -> Result<[u8; 3], String> {
    match v.as_array() {
        Some(c) if c.len() == 3 => {
            let ch = |i: usize| {
                c[i].as_u64()
                    .map(|n| n.min(255) as u8)
                    .ok_or("color must be [r,g,b]")
            };
            Ok([ch(0)?, ch(1)?, ch(2)?])
        }
        _ => Err("color must be [r,g,b]".into()),
    }
}

pub(super) fn parse_floor(v: &Value) -> Result<FloorAssignment, String> {
    const MIN_FLOOR: i64 = -100;
    const MAX_FLOOR: i64 = 100;
    const MAX_SPAN: i64 = 50;
    let check = |f: i64| -> Result<i32, String> {
        if !(MIN_FLOOR..=MAX_FLOOR).contains(&f) {
            return Err(format!("'floor' must be between {} and {}", MIN_FLOOR, MAX_FLOOR));
        }
        Ok(f as i32)
    };
    if let Some(f) = v.as_i64() {
        return Ok(FloorAssignment::Single(check(f)?));
    }
    match v
        .as_array()
        .map(|a| a.iter().map(Value::as_i64).collect::<Vec<_>>())
        .as_deref()
    {
        Some([Some(a), Some(b)]) if a == b => Ok(FloorAssignment::Single(check(*a)?)),
        Some([Some(a), Some(b)]) => {
            let a = check(*a)?;
            let b = check(*b)?;
            if (a as i64 - b as i64).abs() > MAX_SPAN {
                return Err(format!("'floor' span cannot exceed {} floors", MAX_SPAN));
            }
            Ok(FloorAssignment::Half(a, b))
        }
        _ => Err("'floor' must be a floor number or [lowest, highest]".into()),
    }
}

pub(super) fn parse_tag(s: &str) -> RoomTag {
    TAGS.iter()
        .find(|t| t.label().eq_ignore_ascii_case(s.trim()))
        .cloned()
        .unwrap_or_else(|| RoomTag::Custom(s.trim().to_string()))
}

pub(super) fn parse_cover(s: &str) -> Result<Option<CoverKind>, String> {
    if s.eq_ignore_ascii_case("default") {
        return Ok(None);
    }
    parse_enum(&COVER_KINDS, s, "cover").map(Some)
}

pub(super) fn parse_light(v: &Value) -> Result<DecorLightSetting, String> {
    match v {
        Value::String(s) if s.eq_ignore_ascii_case("default") => Ok(DecorLightSetting::Default),
        Value::String(s) if s.eq_ignore_ascii_case("off") => Ok(DecorLightSetting::Off),
        Value::Object(_) => {
            let bright = opt_f32(v, "bright")?.ok_or("light needs 'bright'")?.max(0.0);
            let dim = opt_f32(v, "dim")?.ok_or("light needs 'dim'")?.max(bright);
            let color = match v.get("color") {
                Some(c) => parse_color(c)?,
                None => DecorLight::TORCH.color,
            };
            Ok(DecorLightSetting::Custom(DecorLight { bright, dim, color }))
        }
        _ => Err("light must be \"default\", \"off\" or {bright, dim, color}".into()),
    }
}

/// Resolve a room on a dungeon/outdoor map by id or unique label.
/// Explicitly rejects hex maps so room/layout/lighting tools cannot corrupt hex map state.
pub(super) fn resolve_room(d: &Dungeon, r: &str) -> Result<String, String> {
    if d.hex_map.is_some() {
        return Err("This is a hex map; use the hex map tools instead of room tools.".into());
    }
    if let Some(room) = d.graph.room_by_id(r) {
        return Ok(room.id.clone());
    }
    let matches: Vec<&Room> = d
        .graph
        .rooms
        .iter()
        .filter(|x| x.label.eq_ignore_ascii_case(r.trim()))
        .collect();
    match matches.as_slice() {
        [one] => Ok(one.id.clone()),
        [] => Err(format!("No room '{}' on this map. get_overview lists the rooms.", r)),
        many => Err(format!(
            "{} rooms are labelled '{}'; use an id: {}",
            many.len(),
            r,
            many.iter().map(|x| x.id.as_str()).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Resolve an encounter's home: a room on a dungeon/outdoor map, or on a hex map
/// either a hex (label / `q,r`) or `"random"` (`""`) for the random encounter table.
pub(super) fn resolve_encounter_home(d: &Dungeon, r: &str) -> Result<String, String> {
    if d.hex_map.is_some() {
        if r.trim().eq_ignore_ascii_case("random") {
            return Ok(String::new());
        }
        return hex::resolve_hex(d, r).map(|h| h.id.clone());
    }
    resolve_room(d, r)
}

/// Resolve the id of another map in the campaign (not the currently active map) by name.
pub(super) fn resolve_other_map(campaign: &Campaign, name: &str) -> Result<String, String> {
    let active = campaign.active_map;
    campaign
        .maps
        .iter()
        .enumerate()
        .find(|(i, m)| *i != active && m.name.eq_ignore_ascii_case(name.trim()))
        .map(|(_, m)| m.id.clone())
        .ok_or_else(|| format!("No other map called '{}'. get_overview lists the maps.", name))
}

/// Human-readable label for a room id, hex id, or empty random-table home.
pub(super) fn label_of(d: &Dungeon, id: &str) -> String {
    if let Some(map) = &d.hex_map {
        if id.is_empty() {
            return "the random table".into();
        }
        if let Some(hex) = map.hexes.iter().find(|h| h.id == id) {
            return hex.name();
        }
    }
    d.graph
        .room_by_id(id)
        .map(|r| r.label.clone())
        .unwrap_or_else(|| id.to_string())
}
