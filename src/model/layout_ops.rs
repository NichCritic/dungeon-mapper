//! Pure spatial layout operations and queries (no UI / `egui` dependencies).
//!
//! Shared by the Spatial editor view, Presentation/Lighting, and MCP layout tools
//! so domain mutations live in one place and are directly unit-testable.

use std::collections::{BTreeSet, HashMap, HashSet};

use super::geometry::CorridorShape;
use super::{
    Connection, CorridorAngle, CorridorSegment, Dungeon, DungeonGraph, ExitPos, GridPos, Room,
    RoomGroup, RoomLayout, SpatialLayout, StoredEdge,
};

/// Fix diagonal segments by inserting corner waypoints.
/// Does NOT remove collinear points — user-placed waypoints are preserved.
pub fn resolve_diagonal_segments(waypoints: &mut Vec<GridPos>) {
    let mut i = 0;
    while i + 1 < waypoints.len() {
        let a = waypoints[i];
        let b = waypoints[i + 1];
        if a.x != b.x && a.y != b.y {
            let corner = GridPos { x: b.x, y: a.y };
            waypoints.insert(i + 1, corner);
            i += 2;
        } else {
            i += 1;
        }
    }
}

/// Clean up auto-inserted corners (collinear/duplicate points) then
/// re-insert corners for diagonals. Used during live drag and group transforms
/// to prevent phantom waypoint accumulation.
pub fn resolve_diagonal_segments_clean(waypoints: &mut Vec<GridPos>) {
    let mut i = 1;
    while i + 1 < waypoints.len() {
        let prev = waypoints[i - 1];
        let curr = waypoints[i];
        let next = waypoints[i + 1];

        let collinear_x = prev.x == curr.x && curr.x == next.x;
        let collinear_y = prev.y == curr.y && curr.y == next.y;
        let duplicate = (curr.x == prev.x && curr.y == prev.y)
            || (curr.x == next.x && curr.y == next.y);

        if collinear_x || collinear_y || duplicate {
            waypoints.remove(i);
        } else {
            i += 1;
        }
    }

    resolve_diagonal_segments(waypoints);
}

/// Collect all distinct floor numbers used by rooms in the graph, sorted.
pub fn collect_floors(graph: &DungeonGraph) -> Vec<i32> {
    let mut floors: Vec<i32> = graph
        .rooms
        .iter()
        .flat_map(|r| r.floor.floors())
        .collect::<BTreeSet<i32>>()
        .into_iter()
        .collect();
    if floors.is_empty() {
        floors.push(0);
    }
    floors
}

/// The corridor covering a grid cell. `shapes` is [`crate::model::geometry::corridor_shapes`]
/// for the layout (computed once by the caller, as this runs per cell).
pub fn corridor_at_grid(
    layout: &SpatialLayout,
    shapes: &[Option<CorridorShape>],
    gx: i32,
    gy: i32,
) -> Option<String> {
    for (ci, corridor) in layout.corridors.iter().enumerate() {
        if let Some(shape) = shapes.get(ci).and_then(Option::as_ref) {
            if shape.contains((gx as f32 + 0.5, gy as f32 + 0.5)) {
                return Some(corridor.connection_id.clone());
            }
            continue;
        }
        for (min_gx, min_gy, max_gx, max_gy) in corridor.run_boxes() {
            if gx >= min_gx && gx < max_gx && gy >= min_gy && gy < max_gy {
                return Some(corridor.connection_id.clone());
            }
        }
    }
    None
}

/// Snap a grid-space point `(gx, gy)` to the nearest valid exit position on a room's perimeter.
pub fn snap_exit_to_perimeter(
    gx: f32,
    gy: f32,
    room_rl: &RoomLayout,
    corridor_width: u32,
) -> ExitPos {
    if room_rl.is_rotated() {
        let local_rl = RoomLayout { x: 0, y: 0, rotation: 0.0, ..room_rl.clone() };
        let (lx, ly) = room_rl.to_local(gx, gy);
        let e = snap_exit_to_perimeter(lx, ly, &local_rl, corridor_width);
        let (x, y) = room_rl.to_world(e.x, e.y);
        return ExitPos { x, y };
    }
    let half = corridor_width as f32 / 2.0;
    let rw = room_rl.width as f32;
    let rh = room_rl.height as f32;
    let rx = room_rl.x as f32;
    let ry = room_rl.y as f32;

    let snap_half = |v: f32| (v * 2.0).round() / 2.0;
    let grid_y = snap_half(gy);
    let grid_x = snap_half(gx);

    let y_min = ry + half;
    let y_max = ry + rh - half;
    let x_min = rx + half;
    let x_max = rx + rw - half;
    let y_clamped = if y_min <= y_max { grid_y.clamp(y_min, y_max) } else { ry + rh * 0.5 };
    let x_clamped = if x_min <= x_max { grid_x.clamp(x_min, x_max) } else { rx + rw * 0.5 };

    let dist = |px: f32, py: f32| (gx - px).hypot(gy - py);
    let faces: [(f32, ExitPos); 4] = [
        (dist(rx + rw, y_clamped), ExitPos { x: rx + rw, y: y_clamped }),
        (dist(rx, y_clamped), ExitPos { x: rx, y: y_clamped }),
        (dist(x_clamped, ry + rh), ExitPos { x: x_clamped, y: ry + rh }),
        (dist(x_clamped, ry), ExitPos { x: x_clamped, y: ry }),
    ];

    faces
        .iter()
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .unwrap()
        .1
}

/// Move a placed room by whole grid squares, as dragging it does: the rooms it
/// contains move with it, a contained room stays inside its container, and pinned
/// corridor ends and exits on its connections shift along. Corridors are re-routed
/// separately ([`reroute_room`]) once the move is finished.
pub fn move_room_by(dungeon: &mut Dungeon, room_id: &str, dx: i32, dy: i32) {
    let room_id = room_id.to_string();
    let connected_ids: Vec<(String, bool, bool)> = dungeon
        .graph
        .connections
        .iter()
        .filter_map(|e| {
            let is_src = e.source_room_id == room_id;
            let is_tgt = e.target_room_id == room_id;
            if is_src || is_tgt {
                Some((e.connection.id.clone(), is_src, is_tgt))
            } else {
                None
            }
        })
        .collect();

    // Collect children to move along with this room (recursive, cycle-safe)
    let mut children_to_move: Vec<String> = Vec::new();
    {
        let mut seen = HashSet::from([room_id.clone()]);
        let mut stack = vec![room_id.clone()];
        while let Some(rid) = stack.pop() {
            for child_id in dungeon.graph.children_of(&rid) {
                if seen.insert(child_id.to_string()) {
                    children_to_move.push(child_id.to_string());
                    stack.push(child_id.to_string());
                }
            }
        }
    }

    // Also collect connections for children (for waypoint/exit shifting)
    let mut child_connected_ids: Vec<(String, String, bool, bool)> = Vec::new();
    for child_id in &children_to_move {
        for e in &dungeon.graph.connections {
            let is_src = e.source_room_id == *child_id;
            let is_tgt = e.target_room_id == *child_id;
            if is_src || is_tgt {
                child_connected_ids.push((e.connection.id.clone(), child_id.clone(), is_src, is_tgt));
            }
        }
    }

    if let Some(layout) = &mut dungeon.layout {
        if let Some(rl) = layout.room_by_id_mut(&room_id) {
            rl.x += dx;
            rl.y += dy;
        }

        for child_id in &children_to_move {
            if let Some(rl) = layout.room_by_id_mut(child_id) {
                rl.x += dx;
                rl.y += dy;
            }
        }

        for corridor in &mut layout.corridors {
            for (conn_id, _, is_src, is_tgt) in &child_connected_ids {
                if corridor.connection_id != *conn_id {
                    continue;
                }
                if !corridor.pinned_waypoints.is_empty() {
                    if *is_src {
                        corridor.pinned_waypoints.first_mut().unwrap().x += dx;
                        corridor.pinned_waypoints.first_mut().unwrap().y += dy;
                    }
                    if *is_tgt {
                        corridor.pinned_waypoints.last_mut().unwrap().x += dx;
                        corridor.pinned_waypoints.last_mut().unwrap().y += dy;
                    }
                }
            }
        }

        // Clamp child rooms to stay within parent bounds and track actual displacement
        let mut actual_dx = dx;
        let mut actual_dy = dy;
        if let Some(parent_id) = dungeon.graph.parent_of(&room_id) {
            let padding = dungeon
                .graph
                .containment_group(parent_id)
                .map(|g| g.containment_padding as i32)
                .unwrap_or(1);
            let parent_bounds = layout
                .room_by_id(parent_id)
                .map(|p| (p.x, p.y, p.width, p.height));
            if let (Some((px, py, pw, ph)), Some(rl)) =
                (parent_bounds, layout.room_by_id_mut(&room_id))
            {
                let min_x = px + padding;
                let min_y = py + padding;
                let max_x = px + pw as i32 - padding - rl.width as i32;
                let max_y = py + ph as i32 - padding - rl.height as i32;
                let prev_x = rl.x;
                let prev_y = rl.y;
                if min_x <= max_x {
                    rl.x = rl.x.clamp(min_x, max_x);
                }
                if min_y <= max_y {
                    rl.y = rl.y.clamp(min_y, max_y);
                }
                actual_dx += rl.x - prev_x;
                actual_dy += rl.y - prev_y;
            }
        }

        for corridor in &mut layout.corridors {
            for (conn_id, is_src, is_tgt) in &connected_ids {
                if corridor.connection_id != *conn_id {
                    continue;
                }
                if !corridor.pinned_waypoints.is_empty() {
                    if *is_src {
                        corridor.pinned_waypoints.first_mut().unwrap().x += actual_dx;
                        corridor.pinned_waypoints.first_mut().unwrap().y += actual_dy;
                    }
                    if *is_tgt {
                        corridor.pinned_waypoints.last_mut().unwrap().x += actual_dx;
                        corridor.pinned_waypoints.last_mut().unwrap().y += actual_dy;
                    }
                }
            }
        }

        for (conn_id, is_src, is_tgt) in &connected_ids {
            if let Some(edge) = dungeon
                .graph
                .connections
                .iter_mut()
                .find(|e| e.connection.id == *conn_id)
            {
                if *is_src {
                    if let Some(ref mut exit) = edge.source_exit {
                        exit.x += actual_dx as f32;
                        exit.y += actual_dy as f32;
                    }
                }
                if *is_tgt {
                    if let Some(ref mut exit) = edge.target_exit {
                        exit.x += actual_dx as f32;
                        exit.y += actual_dy as f32;
                    }
                }
            }
        }
    }

    for (conn_id, _, is_src, is_tgt) in &child_connected_ids {
        if let Some(edge) = dungeon
            .graph
            .connections
            .iter_mut()
            .find(|e| e.connection.id == *conn_id)
        {
            if *is_src {
                if let Some(ref mut exit) = edge.source_exit {
                    exit.x += dx as f32;
                    exit.y += dy as f32;
                }
            }
            if *is_tgt {
                if let Some(ref mut exit) = edge.target_exit {
                    exit.x += dx as f32;
                    exit.y += dy as f32;
                }
            }
        }
    }
}

/// Re-route the corridors of a room that moved or turned.
pub fn reroute_room(dungeon: &mut Dungeon, room_id: &str) {
    if let Some(layout) = &mut dungeon.layout {
        let affected = HashSet::from([room_id.to_string()]);
        layout.corridors =
            crate::solver::corridor::route_corridors_for_rooms(&dungeon.graph, layout, &affected);
        crate::solver::corridor::compute_wall_openings(&dungeon.graph, layout);
        layout.recheck_corridor_overlaps();
    }
}

/// Duplicate a group of rooms (copying its rooms, internal connections, and layout placement).
pub fn duplicate_group(dungeon: &mut Dungeon, room_ids: &[String], group_idx: usize) {
    let room_id_set: HashSet<&String> = room_ids.iter().collect();

    let mut group_max_x = i32::MIN;
    let mut group_min_x = i32::MAX;
    if let Some(layout) = &dungeon.layout {
        for rid in room_ids {
            if let Some(rl) = layout.room_by_id(rid) {
                group_min_x = group_min_x.min(rl.x);
                group_max_x = group_max_x.max(rl.x + rl.width as i32);
            }
        }
    }
    let offset_x = if group_max_x > group_min_x {
        group_max_x - group_min_x + 2
    } else {
        10
    };

    let mut id_map: HashMap<String, String> = HashMap::new();
    for old_id in room_ids {
        if let Some(old_room) = dungeon.graph.room_by_id(old_id).cloned() {
            let mut new_room = Room::new(old_room.label.clone());
            new_room.tags = old_room.tags;
            new_room.size_hint = old_room.size_hint;
            new_room.grid_width = old_room.grid_width;
            new_room.grid_height = old_room.grid_height;
            new_room.shape = old_room.shape;
            new_room.allow_rotation = old_room.allow_rotation;
            id_map.insert(old_id.clone(), new_room.id.clone());

            if let Some(&(gx, gy)) = dungeon.graph.graph_positions.get(old_id) {
                dungeon
                    .graph
                    .graph_positions
                    .insert(new_room.id.clone(), (gx + 150.0, gy));
            }

            dungeon.graph.add_room(new_room);
        }
    }

    let edges_to_clone: Vec<StoredEdge> = dungeon
        .graph
        .connections
        .iter()
        .filter(|e| room_id_set.contains(&e.source_room_id) && room_id_set.contains(&e.target_room_id))
        .cloned()
        .collect();
    for old_edge in &edges_to_clone {
        if let (Some(new_src), Some(new_tgt)) = (
            id_map.get(&old_edge.source_room_id),
            id_map.get(&old_edge.target_room_id),
        ) {
            let mut new_conn = Connection::new(old_edge.connection.connection_type);
            new_conn.corridor_width = old_edge.connection.corridor_width;
            new_conn.double_door = old_edge.connection.double_door;
            new_conn.label = old_edge.connection.label.clone();
            new_conn.min_length = old_edge.connection.min_length;
            new_conn.max_length = old_edge.connection.max_length;
            dungeon
                .graph
                .add_connection(new_src.clone(), new_tgt.clone(), new_conn);
        }
    }

    if let Some(layout) = &mut dungeon.layout {
        let new_rooms: Vec<RoomLayout> = room_ids
            .iter()
            .filter_map(|old_id| {
                let rl = layout.room_by_id(old_id)?;
                let new_id = id_map.get(old_id)?;
                Some(RoomLayout {
                    room_id: new_id.clone(),
                    x: rl.x + offset_x,
                    y: rl.y,
                    width: rl.width,
                    height: rl.height,
                    violations: Vec::new(),
                    wall_openings: Vec::new(),
                    rotation: rl.rotation,
                })
            })
            .collect();
        layout.rooms.extend(new_rooms);

        let new_corridors: Vec<CorridorSegment> = edges_to_clone
            .iter()
            .filter_map(|old_edge| {
                let new_conn_id = dungeon
                    .graph
                    .connections
                    .iter()
                    .find(|e| {
                        id_map
                            .get(&old_edge.source_room_id)
                            .is_some_and(|s| s == &e.source_room_id)
                            && id_map
                                .get(&old_edge.target_room_id)
                                .is_some_and(|t| t == &e.target_room_id)
                    })
                    .map(|e| e.connection.id.clone())?;
                let old_corridor = layout.corridor_for(&old_edge.connection.id)?;
                Some(CorridorSegment {
                    connection_id: new_conn_id,
                    waypoints: old_corridor
                        .waypoints
                        .iter()
                        .map(|wp| GridPos { x: wp.x + offset_x, y: wp.y })
                        .collect(),
                    width: old_corridor.width,
                    invalid: false,
                    pinned_waypoints: Vec::new(),
                    floor: old_corridor.floor,
                    angle: old_corridor.angle,
                })
            })
            .collect();
        layout.corridors.extend(new_corridors);
    }

    let new_room_ids: Vec<String> = id_map.values().cloned().collect();
    let old_group = &dungeon.graph.groups[group_idx];
    let mut new_group = RoomGroup::new(format!("{} (copy)", old_group.label));
    new_group.room_ids = new_room_ids;
    new_group.max_width = old_group.max_width;
    new_group.max_height = old_group.max_height;
    dungeon.graph.groups.push(new_group);
}

/// Rotate a group of rooms 90° about the group's center.
pub fn rotate_group(dungeon: &mut Dungeon, room_ids: &[String]) {
    transform_group(dungeon, room_ids, true, |(cx, cy), (x, y)| {
        (cx + (y - cy), cy - (x - cx))
    });
}

/// Mirror a group of rooms horizontally or vertically about the group's center.
pub fn flip_group(dungeon: &mut Dungeon, room_ids: &[String], horizontal: bool) {
    transform_group(dungeon, room_ids, false, move |(cx, cy), (x, y)| {
        if horizontal {
            (2.0 * cx - x, y)
        } else {
            (x, 2.0 * cy - y)
        }
    });
}

/// Move a group of rooms by `xf` (given the group's center and a point): rooms by
/// their centers, plus the waypoints and pins of corridors inside the group and the
/// exits of every connection touching it. `quarter_turn` swaps room footprints;
/// otherwise `xf` is a mirror, which reverses each room's rotation.
fn transform_group(
    dungeon: &mut Dungeon,
    room_ids: &[String],
    quarter_turn: bool,
    xf: impl Fn((f32, f32), (f32, f32)) -> (f32, f32),
) {
    let Some(layout) = &mut dungeon.layout else { return };
    let centers: Vec<(f32, f32)> = room_ids
        .iter()
        .filter_map(|rid| layout.room_by_id(rid))
        .map(|rl| rl.center())
        .collect();
    if centers.is_empty() {
        return;
    }
    let n = centers.len() as f32;
    let center = (
        centers.iter().map(|c| c.0).sum::<f32>() / n,
        centers.iter().map(|c| c.1).sum::<f32>() / n,
    );

    for rid in room_ids {
        if let Some(rl) = layout.room_by_id_mut(rid) {
            let (new_cx, new_cy) = xf(center, rl.center());
            if quarter_turn {
                std::mem::swap(&mut rl.width, &mut rl.height);
            } else {
                rl.rotation = -rl.rotation;
            }
            rl.x = (new_cx - rl.width as f32 / 2.0).round() as i32;
            rl.y = (new_cy - rl.height as f32 / 2.0).round() as i32;
        }
    }

    let in_group: HashSet<&String> = room_ids.iter().collect();
    let move_grid = |p: &mut GridPos| {
        let (x, y) = xf(center, (p.x as f32, p.y as f32));
        (p.x, p.y) = (x.round() as i32, y.round() as i32);
    };
    for corridor in &mut layout.corridors {
        let Some(edge) = dungeon.graph.connection_by_id(&corridor.connection_id) else {
            continue;
        };
        if !(in_group.contains(&edge.source_room_id) && in_group.contains(&edge.target_room_id)) {
            continue;
        }
        corridor.waypoints.iter_mut().for_each(move_grid);
        corridor.pinned_waypoints.iter_mut().for_each(move_grid);
        if edge.connection.corridor_angle == CorridorAngle::Orthogonal {
            resolve_diagonal_segments_clean(&mut corridor.waypoints);
        }
    }
    // Exits sit on a room's wall: move them with the room, then snap back onto the wall
    for edge in &mut dungeon.graph.connections {
        let cw = edge.connection.corridor_width;
        for (room_id, exit) in [
            (&edge.source_room_id, &mut edge.source_exit),
            (&edge.target_room_id, &mut edge.target_exit),
        ] {
            let (Some(e), Some(rl)) = (
                exit.as_mut(),
                layout.room_by_id(room_id).filter(|_| in_group.contains(room_id)),
            ) else {
                continue;
            };
            let (x, y) = xf(center, (e.x, e.y));
            *e = snap_exit_to_perimeter(x, y, rl, cw);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConnectionType, FloorAssignment};

    #[test]
    fn flipping_a_group_moves_pins_and_exits_with_it() {
        let mut d = Dungeon::new("t".into());
        let (a, b) = (Room::new("A".into()), Room::new("B".into()));
        let (aid, bid) = (a.id.clone(), b.id.clone());
        d.graph.add_room(a);
        d.graph.add_room(b);
        d.graph
            .add_connection(aid.clone(), bid.clone(), Connection::new(ConnectionType::Door));
        d.graph.connections[0].source_exit = Some(ExitPos { x: 4.0, y: 2.0 });
        let rl = |id: &str, x: i32| RoomLayout {
            room_id: id.into(),
            x,
            y: 0,
            width: 4,
            height: 4,
            violations: Vec::new(),
            wall_openings: Vec::new(),
            rotation: 0.0,
        };
        let mut layout = SpatialLayout::new();
        layout.rooms = vec![rl(&aid, 0), rl(&bid, 10)];
        let pins = vec![
            GridPos { x: 4, y: 2 },
            GridPos { x: 7, y: 2 },
            GridPos { x: 10, y: 2 },
        ];
        layout.corridors = vec![CorridorSegment {
            connection_id: d.graph.connections[0].connection.id.clone(),
            waypoints: pins.clone(),
            width: 2,
            invalid: false,
            pinned_waypoints: pins,
            floor: FloorAssignment::default(),
            angle: CorridorAngle::Orthogonal,
        }];
        d.layout = Some(layout);
        flip_group(&mut d, &[aid.clone(), bid.clone()], true);
        let layout = d.layout.as_ref().unwrap();
        assert_eq!(layout.room_by_id(&aid).unwrap().x, 10);
        let xs: Vec<i32> = layout.corridors[0].pinned_waypoints.iter().map(|p| p.x).collect();
        assert_eq!(xs, vec![10, 7, 4]);
        let e = d.graph.connections[0].source_exit.unwrap();
        assert_eq!((e.x, e.y), (10.0, 2.0));
    }
}
