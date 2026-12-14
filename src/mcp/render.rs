//! Off-thread PNG map rendering jobs for the MCP `render_map` tool.
//!
//! Snapshots the minimal immutable data on the UI thread and returns a `Send` closure
//! that renders and PNG-encodes the image on a worker thread.

use serde_json::Value;

use super::args::opt_bool;
use super::tools::ToolCtx;
use super::ToolOutput;
use crate::model::{ConnectionType, HexCoord, HexMap, Theme};

/// Longest side of a rendered map, in pixels.
const RENDER_MAX_PX: f32 = 1568.0;

pub(super) type RenderJob = Box<dyn FnOnce() -> Result<ToolOutput, String> + Send>;

/// A picture of a hex map, with a caption placing each hex in it.
fn hex_render_job(map: HexMap, theme: Theme, players: bool) -> Result<RenderJob, String> {
    let shown: Vec<HexCoord> = crate::render::hex::visible_hexes(&map, players)
        .into_iter()
        .collect();
    let ext = map.extents(&shown).ok_or(if players {
        "The players haven't seen any hexes yet."
    } else {
        "The map has no hexes."
    })?;
    Ok(Box::new(move || {
        let span = (ext.2 - ext.0).max(ext.3 - ext.1).max(1.0);
        let scale = (RENDER_MAX_PX / span).min(4.0).max(0.05);
        if (ext.2 - ext.0) * scale > 4096.0 || (ext.3 - ext.1) * scale > 4096.0 {
            return Err("Hex map extents are too large to render as an image.".into());
        }
        let (png, (ox, oy)) = crate::ui::hex_view::render_png(&map, &theme, players, ext, scale)
            .ok_or("Couldn't draw the map")?;
        let mut caption = format!(
            "{}Hex map, {} hexes shown, each {} miles across ({} px from side to side). The image has no text; hex centres in pixels:",
            if players { "What the players see. " } else { "" },
            shown.len(),
            map.miles_per_hex,
            (crate::model::HEX_SIZE * 1.732 * scale) as i32,
        );
        for c in &shown {
            let Some(hex) = map.hex(*c) else { continue };
            let (x, y) = map.orientation.center(*c);
            caption.push_str(&format!(
                "\n- [{}, {}] {} ({}): ({}, {})",
                c.q,
                c.r,
                hex.name(),
                hex.terrain.label(),
                ((x - ox) * scale) as i32,
                ((y - oy) * scale) as i32
            ));
        }
        Ok(ToolOutput::png(&png, caption))
    }))
}

/// Snapshot what the render needs; the returned job draws it off the UI thread.
pub(super) fn render_job(ctx: &ToolCtx, args: &Value) -> Result<RenderJob, String> {
    let d = &*ctx.dungeon;
    if let Some(map) = &d.hex_map {
        return hex_render_job(
            map.clone(),
            d.theme.clone(),
            opt_bool(args, "players")?.unwrap_or(false),
        );
    }
    let layout = d
        .layout
        .as_ref()
        .ok_or("The map hasn't been laid out yet: open the Spatial view in the app first.")?;
    let floor = if opt_bool(args, "all_floors")?.unwrap_or(false) {
        None
    } else {
        match args.get("floor") {
            Some(v) if !v.is_null() => {
                Some(v.as_i64().ok_or("'floor' must be a whole number")? as i32)
            }
            _ => *ctx.current_floor,
        }
    };
    let layout = match floor {
        Some(f) => layout.filtered_to_floor(&d.graph, f),
        None => layout.clone(),
    };
    if layout.rooms.is_empty() {
        return Err(match floor {
            Some(f) => format!("Nothing is laid out on floor {}.", f),
            None => "Nothing is laid out yet.".into(),
        });
    }
    let players = opt_bool(args, "players")?.unwrap_or(false);
    let (graph, theme, feet_per_square) =
        (d.graph.clone(), d.theme.clone(), d.feet_per_square);
    Ok(Box::new(move || {
        use crate::util::GRID_PX;
        let (min_x, min_y, max_x, max_y) = layout.extents();
        let margin: i32 = 1;
        let gw = (max_x as i64 - min_x as i64 + 2 * margin as i64).max(1) as f32;
        let gh = (max_y as i64 - min_y as i64 + 2 * margin as i64).max(1) as f32;
        let px = (RENDER_MAX_PX / gw.max(gh)).min(40.0);
        let w = (gw * px).ceil() as u32;
        let h = (gh * px).ceil() as u32;
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return Err("Map extents are too large to render as an image.".into());
        }
        let mut renderer = crate::render::ImageRenderer::new(w, h, px / GRID_PX);
        renderer.offset_x = (min_x - margin) as f32 * GRID_PX;
        renderer.offset_y = (min_y - margin) as f32 * GRID_PX;
        let options = crate::render::themed::RenderOptions {
            show_grid: true,
            show_labels: true,
            show_notes: false,
            show_secrets: !players,
            show_decor: true,
            show_lighting: true,
        };
        crate::render::themed::render_themed(&mut renderer, &graph, &layout, &theme, &options);
        let mut png = std::io::Cursor::new(Vec::new());
        renderer
            .image
            .write_to(&mut png, image::ImageFormat::Png)
            .map_err(|e| e.to_string())?;
        let (ox, oy) = ((min_x - margin) as f32, (min_y - margin) as f32);
        let mut caption = format!(
            "{}. Each grid square ({} ft) is {} px; the top-left pixel is grid ({}, {}).\n\
             The image has no text, so here is where each room is (bounding box):",
            floor.map_or("All floors".to_string(), |f| format!("Floor {}", f)),
            feet_per_square,
            px,
            ox,
            oy,
        );
        for rl in &layout.rooms {
            let (x0, y0, x1, y1) = rl.aabb();
            let label = graph
                .room_by_id(&rl.room_id)
                .map_or("?", |r| r.label.as_str());
            caption.push_str(&format!(
                "\n- {}: grid ({}, {}) to ({}, {}); pixels ({}, {}) to ({}, {})",
                label,
                x0,
                y0,
                x1,
                y1,
                ((x0 - ox) * px) as i32,
                ((y0 - oy) * px) as i32,
                ((x1 - ox) * px) as i32,
                ((y1 - oy) * px) as i32,
            ));
        }
        if !players
            && graph
                .connections
                .iter()
                .any(|e| e.connection.connection_type == ConnectionType::Secret)
        {
            caption.push_str("\nSecret doors aren't marked in the image; get_overview lists them.");
        }
        Ok(ToolOutput::png(&png.into_inner(), caption))
    }))
}
