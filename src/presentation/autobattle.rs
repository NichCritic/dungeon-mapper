//! Pure combat preparation, saving-throw, and room autobattle logic (no UI dependencies).

use std::collections::HashMap;

use rand::Rng;

use crate::data::MonsterDatabase;
use crate::model::combat_stats::CombatStatsCache;
use crate::model::{Dungeon, Monster, MonsterRef, SaveAbility};

use super::combat_sim;
use super::combat_tracker::{
    resolve_monster, CombatTracker, MonsterInstanceId, STANDARD_CONDITIONS,
};
use super::dice;
use super::PresentationState;

/// Per-monster prep data for the combat prep workflow.
#[derive(Clone, Debug, Default)]
pub struct CombatPrepMonster {
    pub initiative: Option<i32>,
    pub hp: Option<i32>,
    pub surprised: bool,
    pub hidden: bool,
    pub conditions: Vec<String>,
}

/// Prep data for all monsters in an encounter, keyed by `"monsterIdx_instanceIdx"`.
#[derive(Clone, Debug, Default)]
pub struct CombatPrepData {
    pub monsters: HashMap<String, CombatPrepMonster>,
}

/// A monster's saving throw modifier: its proficient save if listed, else the raw ability modifier.
pub fn monster_save_modifier(monster: &Monster, ability: &SaveAbility) -> i32 {
    let (key, score) = match ability {
        SaveAbility::Str => ("str", monster.str_score),
        SaveAbility::Dex => ("dex", monster.dex_score),
        SaveAbility::Con => ("con", monster.con_score),
        SaveAbility::Int => ("int", monster.int_score),
        SaveAbility::Wis => ("wis", monster.wis_score),
        SaveAbility::Cha => ("cha", monster.cha_score),
    };
    monster
        .save
        .get(key)
        .and_then(|s| s.trim_start_matches('+').parse::<i32>().ok())
        .unwrap_or_else(|| Monster::modifier(score) as i32)
}

/// Map a parsed ability's save text ("DEX", "Dexterity", ...) onto a [`SaveAbility`].
pub fn save_ability_from_str(text: &str) -> Option<SaveAbility> {
    match text.to_ascii_uppercase().get(..3)? {
        "STR" => Some(SaveAbility::Str),
        "DEX" => Some(SaveAbility::Dex),
        "CON" => Some(SaveAbility::Con),
        "INT" => Some(SaveAbility::Int),
        "WIS" => Some(SaveAbility::Wis),
        "CHA" => Some(SaveAbility::Cha),
        _ => None,
    }
}

/// Apply surprise, hidden, HP, and condition presets from prep data to a combat tracker.
pub fn apply_prep_to_tracker(tracker: &mut CombatTracker, enc_id: &str, prep: &CombatPrepData) {
    for (key, pm) in &prep.monsters {
        let Some((m_idx, instance)) = parse_prep_key(key) else {
            continue;
        };
        let mid = MonsterInstanceId {
            encounter_id: enc_id.to_string(),
            monster_index: m_idx,
            instance,
        };
        if let Some(inst) = tracker.instances.get_mut(&mid) {
            inst.surprised = pm.surprised;
            inst.hidden = pm.hidden;
            if let Some(hp) = pm.hp {
                inst.current_hp = hp.max(0);
                inst.is_dead = inst.current_hp <= 0;
            }
            for (i, cond) in STANDARD_CONDITIONS.iter().enumerate() {
                if i < inst.conditions.len() {
                    inst.conditions[i] = pm.conditions.iter().any(|c| c == cond);
                }
            }
        }
    }
}

/// Apply pre-rolled initiative values from prep data onto tracker instances.
/// Should be called before `roll_all_initiative`, which will skip these.
pub fn apply_prep_initiative(tracker: &mut CombatTracker, enc_id: &str, prep: &CombatPrepData) {
    for (key, pm) in &prep.monsters {
        let Some(init) = pm.initiative else { continue };
        let Some((m_idx, instance)) = parse_prep_key(key) else {
            continue;
        };
        let mid = MonsterInstanceId {
            encounter_id: enc_id.to_string(),
            monster_index: m_idx,
            instance,
        };
        if let Some(inst) = tracker.instances.get_mut(&mid) {
            inst.initiative = Some(init);
        }
    }
}

fn parse_prep_key(key: &str) -> Option<(usize, usize)> {
    let (a, b) = key.split_once('_')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// After a tick, apply room hazards and run FFA battles in rooms with multiple encounters.
pub fn run_autobattles(
    presentation: &mut PresentationState,
    dungeon: &mut Dungeon,
    monster_db: &MonsterDatabase,
    combat_stats_cache: &mut CombatStatsCache,
) {
    let mut rooms: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, enc) in dungeon.encounters.iter().enumerate() {
        if presentation.defeated_encounters.contains(&enc.id) {
            continue;
        }
        let room_id = presentation.encounter_room(enc).to_string();
        rooms.entry(room_id).or_default().push(i);
    }

    for enc_indices in rooms.values() {
        let hazard_indices: Vec<usize> = enc_indices
            .iter()
            .copied()
            .filter(|&i| dungeon.encounters[i].is_hazard())
            .collect();
        let combat_indices: Vec<usize> = enc_indices
            .iter()
            .copied()
            .filter(|&i| !dungeon.encounters[i].is_hazard())
            .collect();

        // Apply hazards to all non-hazard encounters in the room
        if !hazard_indices.is_empty() && !combat_indices.is_empty() {
            let mut rng = rand::thread_rng();
            for &haz_idx in &hazard_indices {
                let Some(hazard) = dungeon.encounters[haz_idx].hazard.clone() else {
                    continue;
                };
                for &enc_idx in &combat_indices {
                    let enc = &dungeon.encounters[enc_idx];
                    let mut total_kills = 0usize;
                    let mut total_monsters = 0u32;
                    for em in &enc.monsters {
                        let Some(monster) =
                            resolve_monster(&em.monster_ref, monster_db, &dungeon.custom_monsters)
                        else {
                            continue;
                        };
                        let save_mod = monster_save_modifier(monster, &hazard.save_ability);
                        let hp = match &em.monster_ref {
                            MonsterRef::Base { .. } => combat_stats_cache.get_or_parse(monster).max_hp,
                            MonsterRef::Custom { id } | MonsterRef::Merged { id } => {
                                combat_stats_cache.get_or_parse_custom(id, monster).max_hp
                            }
                        };
                        for _ in 0..em.count {
                            total_monsters += 1;
                            let saved = if let Some(dc) = hazard.save_dc {
                                rng.gen_range(1..=20) + save_mod >= dc as i32
                            } else {
                                false
                            };
                            if !saved && !hazard.damage.is_empty() {
                                let dmg = dice::roll_dice_expr(&hazard.damage);
                                if dmg >= hp {
                                    total_kills += 1;
                                }
                            }
                        }
                    }
                    if total_kills >= total_monsters as usize && total_monsters > 0 {
                        presentation.defeated_encounters.insert(enc.id.clone());
                    }
                }
            }
        }

        // Run FFA between surviving non-hazard encounters
        let live_combat: Vec<usize> = combat_indices
            .iter()
            .copied()
            .filter(|i| !presentation.defeated_encounters.contains(&dungeon.encounters[*i].id))
            .collect();
        if live_combat.len() < 2 {
            continue;
        }

        let mut groups: Vec<Vec<combat_sim::SimCombatant>> = Vec::new();
        let mut side_to_enc: Vec<usize> = Vec::new();
        for &enc_idx in &live_combat {
            let side = groups.len();
            let enc = &dungeon.encounters[enc_idx];
            let combatants = combat_sim::build_combatants_from_encounter(
                enc,
                monster_db,
                &dungeon.custom_monsters,
                combat_stats_cache,
                side,
                Some(&dungeon.session.encounter_hp),
            );
            if !combatants.is_empty() {
                groups.push(combatants);
                side_to_enc.push(enc_idx);
            }
        }
        if groups.len() < 2 {
            continue;
        }

        let result = combat_sim::run_combat_ffa(&groups);

        // Persist per-monster HP and mark wiped-out encounters as defeated
        for (side, &enc_idx) in side_to_enc.iter().enumerate() {
            let enc = &dungeon.encounters[enc_idx];
            let side_results: Vec<&combat_sim::SimCombatantResult> = result
                .combatants
                .iter()
                .filter(|c| c.side == side)
                .collect();

            let mut result_idx = 0;
            for (m_idx, em) in enc.monsters.iter().enumerate() {
                if resolve_monster(&em.monster_ref, monster_db, &dungeon.custom_monsters).is_none() {
                    continue;
                }
                for instance in 0..em.count {
                    if result_idx < side_results.len() {
                        let key = format!("{}/{}/{}", enc.id, m_idx, instance);
                        dungeon
                            .session
                            .encounter_hp
                            .insert(key, side_results[result_idx].current_hp);
                        result_idx += 1;
                    }
                }
            }

            if !side_results.is_empty() && side_results.iter().all(|c| c.current_hp <= 0) {
                presentation.defeated_encounters.insert(enc.id.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monster_json(json: &str) -> Monster {
        serde_json::from_str(json).expect("monster json")
    }

    #[test]
    fn monster_save_modifier_prefers_proficient_save() {
        let m = monster_json(r#"{"name":"Ogre","source":"T","con":16,"save":{"con":"+7"}}"#);
        assert_eq!(monster_save_modifier(&m, &SaveAbility::Con), 7);
    }

    #[test]
    fn monster_save_modifier_falls_back_to_ability_modifier() {
        let m = monster_json(r#"{"name":"Ogre","source":"T","dex":8,"wis":15}"#);
        assert_eq!(monster_save_modifier(&m, &SaveAbility::Dex), -1);
        assert_eq!(monster_save_modifier(&m, &SaveAbility::Wis), 2);
    }

    #[test]
    fn save_ability_from_str_accepts_short_and_long_forms() {
        assert_eq!(save_ability_from_str("DEX"), Some(SaveAbility::Dex));
        assert_eq!(save_ability_from_str("Wisdom"), Some(SaveAbility::Wis));
        assert_eq!(save_ability_from_str(""), None);
        assert_eq!(save_ability_from_str("XYZ"), None);
    }
}
