use std::path::Path;

use crate::model::Dungeon;
use crate::render::ImageRenderer;
use crate::render::themed::RenderOptions;
use crate::util::GRID_PX;

pub fn export_png(
    dungeon: &Dungeon,
    path: &Path,
    dm_mode: bool,
    scale_multiplier: u32,
) -> Result<(), String> {
    let layout = dungeon.layout.as_ref().ok_or("No layout to export")?;

    let (min_x, min_y, max_x, max_y) = layout.extents();
    let margin: i64 = 2;
    let grid_w = (max_x as i64 - min_x as i64 + margin * 2).max(1);
    let grid_h = (max_y as i64 - min_y as i64 + margin * 2).max(1);

    let scale = GRID_PX * scale_multiplier.max(1) as f32;
    let width_f = grid_w as f64 * scale as f64;
    let height_f = grid_h as f64 * scale as f64;
    const MAX_DIM: f64 = 16384.0;
    const MAX_PIXELS: f64 = 128_000_000.0;
    if !width_f.is_finite()
        || !height_f.is_finite()
        || width_f > MAX_DIM
        || height_f > MAX_DIM
        || width_f * height_f > MAX_PIXELS
    {
        return Err(format!(
            "Export image size ({:.0}x{:.0} px) exceeds safe limit",
            width_f, height_f
        ));
    }
    let width = width_f as u32;
    let height = height_f as u32;

    let mut renderer = ImageRenderer::new(width, height, scale / GRID_PX);
    renderer.offset_x = (min_x as i64 - margin) as f32 * GRID_PX;
    renderer.offset_y = (min_y as i64 - margin) as f32 * GRID_PX;

    let options = RenderOptions {
        show_grid: dungeon.theme.grid_visible,
        show_labels: true,
        show_notes: dm_mode,
        show_secrets: dm_mode,
        show_decor: true,
        show_lighting: true,
    };
    crate::render::themed::render_themed(
        &mut renderer,
        &dungeon.graph,
        layout,
        &dungeon.theme,
        &options,
    );

    renderer
        .image
        .save(path)
        .map_err(|e| e.to_string())
}
