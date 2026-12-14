use crate::model::*;
use crate::data::MonsterDatabase;
use crate::presentation::{PresentationState, Visibility};
use crate::presentation::combat_tracker::CombatantId;
use crate::presentation::tokens::{self, TokenStyle};
use crate::presentation::{cover_ui, lighting};
use crate::render::bg_cache::BackgroundRenderCache;
use crate::render::themed::RenderOptions;
use crate::ui::canvas_common::{handle_pan_zoom, truncate_to_fit, ViewState};
use crate::util::{ViewTransform, GRID_PX};

pub struct PlayerViewState {
    pub view: ViewState,
    pub render_cache: BackgroundRenderCache,
    /// Canvas size from the last frame, used by sidebar for centering.
    pub canvas_size: egui::Vec2,
    /// When true, pan and zoom are disabled on the player view.
    pub locked: bool,
    /// Map rotation in 90° increments (0, 1, 2, 3 = 0°, 90°, 180°, 270°).
    pub map_rotation: u8,
    /// A hex map's drawing, and whether the view has been fitted to what's been seen.
    pub hex_cache: crate::ui::hex_view::HexCanvasCache,
    pub hex_fitted: bool,
}

impl Default for PlayerViewState {
    fn default() -> Self {
        Self {
            view: ViewState::default(),
            render_cache: BackgroundRenderCache::default(),
            canvas_size: egui::Vec2::ZERO,
            locked: false,
            map_rotation: 0,
            hex_cache: Default::default(),
            hex_fitted: false,
        }
    }
}

fn player_input_hash(
    layout: &SpatialLayout,
    theme: &Theme,
    presentation: &PresentationState,
    dungeon: &Dungeon,
) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    crate::render::bg_cache::map_render_hash(&mut h, layout, &dungeon.graph, theme, true);
    for (room_id, vis) in &presentation.room_visibility {
        room_id.hash(&mut h);
        std::mem::discriminant(vis).hash(&mut h);
    }
    presentation.doors_open.len().hash(&mut h);
    for conn_id in &presentation.doors_open {
        conn_id.hash(&mut h);
    }
    let lights = dungeon.all_lights();
    lights.len().hash(&mut h);
    for light in &lights {
        light.hash_into(&mut h);
    }
    dungeon.ambient_light.to_bits().hash(&mut h);
    presentation.show_labels_player.hash(&mut h);
    presentation.show_sheep_player.hash(&mut h);
    presentation.los_lighting.hash(&mut h);
    presentation.current_floor.hash(&mut h);
    presentation.ghost_lower_floors.hash(&mut h);
    h.finish()
}

/// Render the player view in a second egui viewport.
pub fn player_viewport(
    ctx: &egui::Context,
    dungeon: &Dungeon,
    presentation: &PresentationState,
    state: &mut PlayerViewState,
    monster_db: &MonsterDatabase,
) {
    // F11 toggles fullscreen
    let f11 = ctx.input(|i| i.key_pressed(egui::Key::F11));
    if f11 {
        let is_fullscreen = ctx.input(|i| i.viewport().fullscreen.unwrap_or(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!is_fullscreen));
    }

    egui::CentralPanel::default().show(ctx, |ui| {
        let (response, painter) = ui.allocate_painter(
            ui.available_size(),
            egui::Sense::click_and_drag(),
        );
        let rect = response.rect;

        let bg = dungeon.theme.background();
        painter.rect_filled(rect, 0.0, egui::Color32::from_rgba_unmultiplied(bg[0], bg[1], bg[2], bg[3]));

        if let Some(map) = &dungeon.hex_map {
            state.canvas_size = rect.size();
            crate::ui::hex_view::player_hex_view(&response, &painter, dungeon, map, presentation.show_labels_player, presentation.show_sheep_player, state);
            return;
        }

        if !state.locked {
            handle_pan_zoom(&response, &mut state.view);
        }
        state.canvas_size = rect.size();
        let rotation_rad = state.map_rotation as f32 * std::f32::consts::FRAC_PI_2;
        let base_transform = ViewTransform::new(state.view.offset, state.view.zoom, rect);
        let transform = base_transform.clone().with_rotation(rotation_rad);

        let Some(full_layout) = &dungeon.layout else {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "No map available yet.",
                egui::FontId::proportional(16.0),
                egui::Color32::from_rgb(150, 150, 150),
            );
            return;
        };
        // Players see the floor the DM is playing on (or every floor)
        let floor = presentation.current_floor;
        let floor_layout;
        let layout: &SpatialLayout = match floor {
            Some(f) => {
                floor_layout = full_layout.filtered_to_floor(&dungeon.graph, f);
                &floor_layout
            }
            None => full_layout,
        };
        let floor_tokens: Vec<crate::model::MapToken> = dungeon.tokens.iter()
            .filter(|t| t.on_floor(floor, &dungeon.graph, full_layout))
            .cloned()
            .collect();

        // Rebuild if inputs changed
        let hash = player_input_hash(layout, &dungeon.theme, presentation, dungeon);
        let options = RenderOptions {
            show_grid: true,
            show_labels: presentation.show_labels_player,
            show_notes: false,
            show_secrets: false,
            show_decor: true,
            show_lighting: !presentation.los_lighting,
        };
        let cache_ready = state.render_cache.ensure_with(hash, "Player View", || {
            // Clone data for background thread (PresentationState isn't Clone due to CombatTracker,
            // so clone just the fields render_player_view needs)
            let graph = dungeon.graph.clone();
            let layout_c = layout.clone();
            let theme = dungeon.theme.clone();
            let pres_snapshot = crate::presentation::PresentationSnapshot {
                room_visibility: presentation.room_visibility.clone(),
                doors_open: presentation.doors_open.clone(),
            };
            let lights: Vec<_> = dungeon.all_lights().into_iter()
                .filter(|l| crate::presentation::lighting::light_in_play(l, &floor_tokens, layout))
                .collect();
            let ambient = dungeon.ambient_light;
            // Lower floors players have seen, faintly, if the DM allows it
            let ghosts = floor.filter(|_| presentation.ghost_lower_floors).map(|f| (full_layout.clone(), f));
            move || {
                let mut recorder = crate::render::recording::RecordingRenderer::new();
                crate::render::presentation::render_player_view_snapshot(
                    &mut recorder, &graph, &layout_c, &theme, &pres_snapshot, &lights, ambient, &options,
                    ghosts.as_ref().map(|(l, f)| (l, *f)),
                );
                recorder.commands
            }
        });

        if cache_ready {
            state.render_cache.paint(&painter, &transform);
        } else {
            crate::ui::canvas_common::paint_render_pending(ui, &painter, rect, state.render_cache.pending_label().unwrap_or("player view"));
        }

        // Precompute floor room z-order and corridor shapes for fog-of-war gating of live overlays
        let order = layout.render_order(&dungeon.graph);
        let shapes = crate::model::geometry::corridor_shapes(layout, &dungeon.graph);
        let cell_fog_visibility = |gx: i32, gy: i32| -> Visibility {
            if let Some(rl) = layout.room_at_grid_ordered(&order, gx, gy) {
                presentation.room_visibility(&rl.room_id).clone()
            } else if let Some(cid) = crate::model::layout_ops::corridor_at_grid(layout, &shapes, gx, gy) {
                crate::presentation::fog::corridor_visibility(&cid, presentation, &dungeon.graph)
            } else {
                Visibility::Hidden
            }
        };

        // Light / vision shading (computed by the DM canvas each frame)
        let light_map = if presentation.los_lighting { presentation.light_cache.as_ref() } else { None };
        if presentation.show_light_player {
            if let Some(map) = light_map {
                lighting::render_light_overlay(&painter, &transform, &map.player_shade_runs, 1.0);
            }
        }
        if presentation.show_vision_player {
            if let Some(map) = light_map {
                lighting::render_vision_rings_filtered(&painter, &transform, map, |center| {
                    let (gx, gy) = (center.0.floor() as i32, center.1.floor() as i32);
                    cell_fog_visibility(gx, gy) != Visibility::Hidden
                });
            }
        }
        // Cover heatmap, limited to fog-revealed cells (and party LOS when lighting is on)
        if presentation.show_cover_player {
            if let Some(c) = presentation.cover_cache.as_ref() {
                let allowed: crate::util::CellSet = c.cells.iter()
                    .map(|&(cell, _)| cell)
                    .filter(|&(gx, gy)| {
                        cell_fog_visibility(gx, gy) != Visibility::Hidden
                            && light_map.is_none_or(|m| m.party_visible.contains(&(gx, gy)))
                    })
                    .collect();
                cover_ui::render_heatmap(&painter, &transform, &c.cells, Some(&allowed));
            }
        }

        // AoE markers (live overlay on player view: only markers in revealed areas on this floor)
        let visible_aoes: Vec<_> = dungeon.aoe_markers.iter()
            .filter(|m| {
                let (gx, gy) = (m.x.floor() as i32, m.y.floor() as i32);
                cell_fog_visibility(gx, gy) != Visibility::Hidden
            })
            .cloned()
            .collect();
        crate::presentation::aoe::render_aoe_markers(&painter, &transform, &visible_aoes, false);

        // Tokens: party always; monsters only where players can currently see
        // (Visible room/corridor on any occupied footprint cell) and not stealth-hidden.
        {
            let infos = tokens::resolve_tokens(dungeon, monster_db, presentation.combat_tracker.as_ref());
            let mut vis_tokens = Vec::new();
            let mut vis_infos = Vec::new();
            for (tok, info) in dungeon.tokens.iter().zip(&infos) {
                if !tok.on_floor(floor, &dungeon.graph, full_layout) {
                    continue;
                }
                let visible = match &tok.kind {
                    TokenKind::Player(_) => true,
                    TokenKind::Monster(_) => {
                        if info.stealth_hidden {
                            false
                        } else {
                            let half = (info.size * 0.5).max(0.25);
                            let x0 = (tok.x - half + 1e-4).floor() as i32;
                            let x1 = (tok.x + half - 1e-4).floor() as i32;
                            let y0 = (tok.y - half + 1e-4).floor() as i32;
                            let y1 = (tok.y + half - 1e-4).floor() as i32;
                            let mut any_visible = false;
                            'cells: for gy in y0..=y1 {
                                for gx in x0..=x1 {
                                    let fog_ok = cell_fog_visibility(gx, gy) == Visibility::Visible;
                                    let seen = match (presentation.show_light_player, light_map) {
                                        (true, Some(map)) => map.party_visible.contains(&(gx, gy)),
                                        _ => true,
                                    };
                                    if fog_ok && seen {
                                        any_visible = true;
                                        break 'cells;
                                    }
                                }
                            }
                            any_visible
                        }
                    }
                };
                if visible {
                    vis_tokens.push(tok.clone());
                    vis_infos.push(info.clone());
                }
            }
            tokens::render_tokens(&painter, ctx, &transform, &vis_tokens, &vis_infos, &TokenStyle {
                show_names: false,
                selected: None,
                player_view: true,
            });
            if presentation.show_cover_player && !presentation.cover_badges.is_empty() {
                let results: Vec<Option<crate::presentation::los::CoverResult>> = vis_tokens.iter().map(|t| {
                    presentation.cover_badges.iter().find(|(k, _)| *k == t.kind).map(|(_, level)| {
                        crate::presentation::los::CoverResult { level: *level, blocked: 0, corner: 0, lines: [((0.0, 0.0), (0.0, 0.0), crate::presentation::los::Block::Clear); 4] }
                    })
                }).collect();
                cover_ui::render_badges(&painter, &transform, &vis_tokens, &vis_infos, &results);
            }
        }

        // Initiative tracker overlay (top-right + bottom-left upside-down)
        if let Some(tracker) = &presentation.combat_tracker {
            if !tracker.initiative_order.is_empty() {
                let lines = build_initiative_display(tracker);
                if !lines.is_empty() {
                    let font = egui::FontId::proportional(14.0);
                    let line_height = 20.0;
                    let padding = 8.0;
                    let box_height = lines.len() as f32 * line_height + padding * 2.0;
                    let bg = egui::Color32::from_rgba_unmultiplied(0, 0, 0, 180);

                    // Pre-layout galleys and measure max width
                    let galleys: Vec<_> = lines.iter().map(|(text, bold)| {
                        let color = if *bold {
                            egui::Color32::WHITE
                        } else {
                            egui::Color32::from_rgb(180, 180, 180)
                        };
                        let galley = painter.layout_no_wrap(text.clone(), font.clone(), color);
                        (galley, *bold)
                    }).collect();
                    let max_width = galleys.iter().map(|(g, _)| g.size().x).fold(0.0f32, f32::max);
                    let box_width = max_width + padding * 2.0;

                    // --- Top-right (normal) ---
                    let tr_rect = egui::Rect::from_min_size(
                        egui::pos2(rect.right() - box_width - 12.0, rect.top() + 12.0),
                        egui::vec2(box_width, box_height),
                    );
                    painter.rect_filled(tr_rect, 6.0, bg);
                    for (i, (galley, _)) in galleys.iter().enumerate() {
                        let pos = egui::pos2(tr_rect.left() + padding, tr_rect.top() + padding + i as f32 * line_height);
                        let shape = egui::epaint::TextShape::new(pos, galley.clone(), egui::Color32::PLACEHOLDER);
                        painter.add(shape);
                    }

                    // --- Bottom-left (upside-down) ---
                    let bl_rect = egui::Rect::from_min_size(
                        egui::pos2(rect.left() + 12.0, rect.bottom() - box_height - 12.0),
                        egui::vec2(box_width, box_height),
                    );
                    painter.rect_filled(bl_rect, 6.0, bg);
                    for (i, (galley, _)) in galleys.iter().enumerate() {
                        // When rotated PI around pos, pos becomes the bottom-right of the text.
                        // Place pos so text fills the box from bottom-right to top-left.
                        let galley_w = galley.size().x;
                        let galley_h = galley.size().y;
                        // Normal position would be (left+padding, top+padding + i*line_height)
                        // Rotated 180° around pos: the text extends left and up from pos.
                        // So pos = normal_pos + (galley_w, galley_h) to compensate.
                        // Lines should be in reverse order (bottom to top when flipped).
                        let rev_i = galleys.len() - 1 - i;
                        let pos = egui::pos2(
                            bl_rect.left() + padding + galley_w,
                            bl_rect.top() + padding + rev_i as f32 * line_height + galley_h,
                        );
                        let mut shape = egui::epaint::TextShape::new(pos, galley.clone(), egui::Color32::PLACEHOLDER);
                        shape.angle = std::f32::consts::PI;
                        painter.add(shape);
                    }
                }
            }
        }

        // Live text overlay for visible room labels
        if !presentation.show_labels_player { return; }
        for rl in &layout.rooms {
            if *presentation.room_visibility(&rl.room_id) != crate::presentation::Visibility::Visible {
                continue;
            }
            if let Some(room) = dungeon.graph.room_by_id(&rl.room_id) {
                let (cx, cy) = crate::util::room_center_px(rl);
                let screen = transform.world_to_screen(egui::pos2(cx, cy));
                let max_width = rl.width as f32 * GRID_PX * transform.zoom;
                let font = egui::FontId::monospace(10.0 * transform.zoom);
                let label = truncate_to_fit(&painter, &room.label, &font, max_width);
                painter.text(
                    screen,
                    egui::Align2::CENTER_CENTER,
                    &label,
                    font,
                    egui::Color32::from_rgb(60, 60, 60),
                );
            }
        }
    });
}

/// Build the initiative display lines for the player view.
/// Returns a list of (text, is_bold) pairs.
///
/// Rules:
/// - If current is an NPC, show "Monsters" as current, then find the next player.
/// - If current is a player and next is an NPC, show: Player (current), Monsters, then next player.
/// - If current is a player and next is also a player, just show current then next.
fn build_initiative_display(
    tracker: &crate::presentation::combat_tracker::CombatTracker,
) -> Vec<(String, bool)> {
    // Filter out dead and stealth-hidden monsters so players aren't leaked hidden combatants
    let visible_indices: Vec<usize> = tracker.initiative_order.iter().enumerate()
        .filter(|(_, id)| match id {
            CombatantId::Player(_) => true,
            CombatantId::Monster(mid) => tracker.instances.get(mid).is_some_and(|m| !m.is_dead && !m.hidden),
        })
        .map(|(i, _)| i)
        .collect();
    if visible_indices.is_empty() {
        return Vec::new();
    }

    let raw_current = tracker.current_turn.min(tracker.initiative_order.len().saturating_sub(1));
    // Pick the current visible entry (or the next visible one wrapping around)
    let current_pos = visible_indices.iter().position(|&i| i >= raw_current).unwrap_or(0);
    let order: Vec<&CombatantId> = visible_indices.iter().map(|&i| &tracker.initiative_order[i]).collect();

    let name_of = |id: &CombatantId| -> Option<String> {
        match id {
            CombatantId::Player(pid) => tracker.players.get(pid).map(|p| p.name.clone()),
            CombatantId::Monster(mid) => tracker.instances.get(mid).map(|m| m.label.clone()),
        }
    };
    let is_player = |id: &CombatantId| -> bool {
        matches!(id, CombatantId::Player(_))
    };

    // Find next distinct player after `start` (wrapping), avoiding duplicating `exclude_idx`
    let next_player_after = |start: usize, exclude_idx: Option<usize>| -> Option<String> {
        for offset in 1..order.len() {
            let idx = (start + offset) % order.len();
            if Some(idx) == exclude_idx {
                continue;
            }
            if is_player(order[idx]) {
                return name_of(order[idx]);
            }
        }
        None
    };

    let mut lines = Vec::new();

    if is_player(order[current_pos]) {
        // Current is a player
        let current_name = name_of(order[current_pos]).unwrap_or_else(|| "?".into());
        lines.push((format!("> {}", current_name), true));

        if order.len() > 1 {
            let next_idx = (current_pos + 1) % order.len();
            if is_player(order[next_idx]) {
                let next_name = name_of(order[next_idx]).unwrap_or_else(|| "?".into());
                lines.push((format!("  {}", next_name), false));
            } else {
                lines.push(("  Monsters".into(), false));
                if let Some(next_pc) = next_player_after(next_idx, Some(current_pos)) {
                    lines.push((format!("  {}", next_pc), false));
                }
            }
        }
    } else {
        // Current is a monster
        lines.push(("> Monsters".into(), true));
        if let Some(next_pc) = next_player_after(current_pos, None) {
            lines.push((format!("  {}", next_pc), false));
        }
    }

    lines
}
