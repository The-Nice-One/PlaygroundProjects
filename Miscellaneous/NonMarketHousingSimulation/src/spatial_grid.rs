//! Per-tile uniform spatial grid for O(1) 2D/3D building picking, viewport box
//! queries, in-place vertex color updates, and highlight mesh extraction.

use std::collections::{HashMap, HashSet};

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{Indices, PrimitiveTopology, VertexAttributeValues};
use bevy::prelude::*;

use crate::components::TileCoord;
use crate::plugin::{MapConfig, RenderMode};

pub const GRID_DIM: usize = 16;
const NUM_CELLS: usize = GRID_DIM * GRID_DIM;

/// Lightweight metadata for one interactive `LotDatabase` building inside a tile's
/// unified building mesh.
#[derive(Debug, Clone)]
pub struct BuildingEntry {
    pub bin: u32,
    pub min: Vec3,
    pub max: Vec3,
    pub center: Vec3,
    pub vert_start: u32,
    pub vert_end: u32,
    pub index_start: u32,
    pub index_end: u32,
}

/// Spatial index for all interactive buildings in a single tile, built off the
/// main thread during tile decoding.
#[derive(Debug, Clone)]
pub struct TileSpatialGrid {
    pub coord: TileCoord,
    /// Tile root world offset (`(dx, 0, dz)` in 3D, `(dx, -dz, 0)` in 2D).
    pub tile_origin: Vec3,
    pub mesh_handle: Handle<Mesh>,
    pub entries: Vec<BuildingEntry>,
    /// `(bin, entry_index)` sorted ascending by `bin` for O(log N) BIN lookup.
    sorted_by_bin: Vec<(u32, u32)>,
    /// World-space 2D bounds across all buildings in this tile (X/Z in 3D, X/Y in 2D).
    pub bounds_min: Vec2,
    pub bounds_max: Vec2,
    pub max_y: f32,
    cell_size: Vec2,
    cell_offsets: [u32; NUM_CELLS + 1],
    cell_entries: Vec<u32>,
}

impl TileSpatialGrid {
    /// Builds a uniform CSR 16×16 grid over `entries` in tile-local coordinates.
    pub fn build(
        coord: TileCoord,
        tile_origin: Vec3,
        is_2d: bool,
        entries: Vec<BuildingEntry>,
    ) -> Self {
        let mut local_min = Vec2::splat(f32::MAX);
        let mut local_max = Vec2::splat(f32::MIN);
        let mut max_y = 1.0f32;

        for e in &entries {
            if is_2d {
                local_min = local_min.min(e.min.truncate());
                local_max = local_max.max(e.max.truncate());
            } else {
                local_min = local_min.min(Vec2::new(e.min.x, e.min.z));
                local_max = local_max.max(Vec2::new(e.max.x, e.max.z));
                max_y = max_y.max(e.max.y);
            }
        }

        if entries.is_empty() {
            local_min = Vec2::ZERO;
            local_max = Vec2::ONE;
        } else {
            local_min -= Vec2::splat(0.1);
            local_max += Vec2::splat(0.1);
        }

        let span = (local_max - local_min).max(Vec2::splat(1.0));
        let cell_size = span / GRID_DIM as f32;

        let mut temp_cells: Vec<Vec<u32>> = vec![Vec::new(); NUM_CELLS];
        let mut sorted_by_bin = Vec::with_capacity(entries.len());

        for (idx, e) in entries.iter().enumerate() {
            sorted_by_bin.push((e.bin, idx as u32));
            let (bmin, bmax) = if is_2d {
                (e.min.truncate(), e.max.truncate())
            } else {
                (Vec2::new(e.min.x, e.min.z), Vec2::new(e.max.x, e.max.z))
            };
            let cx0 = cell_coord(bmin.x, local_min.x, cell_size.x);
            let cx1 = cell_coord(bmax.x, local_min.x, cell_size.x);
            let cy0 = cell_coord(bmin.y, local_min.y, cell_size.y);
            let cy1 = cell_coord(bmax.y, local_min.y, cell_size.y);

            for cy in cy0..=cy1 {
                let row = cy * GRID_DIM;
                for cx in cx0..=cx1 {
                    temp_cells[row + cx].push(idx as u32);
                }
            }
        }

        sorted_by_bin.sort_unstable_by_key(|&(bin, _)| bin);

        let mut cell_offsets = [0u32; NUM_CELLS + 1];
        let mut total = 0usize;
        for (i, cell) in temp_cells.iter().enumerate() {
            cell_offsets[i] = total as u32;
            total += cell.len();
        }
        cell_offsets[NUM_CELLS] = total as u32;

        let mut cell_entries = Vec::with_capacity(total);
        for cell in temp_cells {
            cell_entries.extend_from_slice(&cell);
        }

        let origin_2d = Vec2::new(tile_origin.x, if is_2d { tile_origin.y } else { tile_origin.z });

        Self {
            coord,
            tile_origin,
            mesh_handle: Handle::default(),
            entries,
            sorted_by_bin,
            bounds_min: origin_2d + local_min,
            bounds_max: origin_2d + local_max,
            max_y,
            cell_size,
            cell_offsets,
            cell_entries,
        }
    }

    #[inline]
    fn cell_slice(&self, cx: usize, cy: usize) -> &[u32] {
        let idx = cy * GRID_DIM + cx;
        let start = self.cell_offsets[idx] as usize;
        let end = self.cell_offsets[idx + 1] as usize;
        &self.cell_entries[start..end]
    }

    /// Returns all entry indices matching `bin` in this tile.
    fn find_by_bin(&self, bin: u32) -> &[ (u32, u32) ] {
        let start = self.sorted_by_bin.partition_point(|&(b, _)| b < bin);
        let end = self.sorted_by_bin[start..].partition_point(|&(b, _)| b == bin) + start;
        &self.sorted_by_bin[start..end]
    }

    fn pick_2d_local(&self, world_pos: Vec2) -> Option<(u32, f32)> {
        if world_pos.x < self.bounds_min.x
            || world_pos.x > self.bounds_max.x
            || world_pos.y < self.bounds_min.y
            || world_pos.y > self.bounds_max.y
        {
            return None;
        }
        let cx = cell_coord(world_pos.x, self.bounds_min.x, self.cell_size.x);
        let cy = cell_coord(world_pos.y, self.bounds_min.y, self.cell_size.y);
        let local_pos = world_pos - self.tile_origin.truncate();

        let mut best: Option<(u32, f32)> = None;
        for &idx in self.cell_slice(cx, cy) {
            let e = &self.entries[idx as usize];
            if local_pos.x >= e.min.x - 0.05
                && local_pos.x <= e.max.x + 0.05
                && local_pos.y >= e.min.y - 0.05
                && local_pos.y <= e.max.y + 0.05
            {
                let dist = e.center.truncate().distance_squared(local_pos);
                if best.is_none_or(|(_, bd)| dist < bd) {
                    best = Some((e.bin, dist));
                }
            }
        }
        best
    }

    fn pick_ray_3d(&self, ray: Ray3d) -> Option<(u32, f32)> {
        let tile_min = Vec3::new(self.bounds_min.x, 0.0, self.bounds_min.y);
        let tile_max = Vec3::new(self.bounds_max.x, self.max_y, self.bounds_max.y);
        let (t_enter, t_exit) = ray_aabb_3d(ray, tile_min, tile_max)?;

        let p_start = ray.origin + *ray.direction * t_enter.max(0.0);
        let p_end = ray.origin + *ray.direction * t_exit;

        let local_origin = Vec2::new(self.bounds_min.x, self.bounds_min.y);
        let mut cx = cell_coord(p_start.x, local_origin.x, self.cell_size.x) as isize;
        let mut cy = cell_coord(p_start.z, local_origin.y, self.cell_size.y) as isize;
        let end_cx = cell_coord(p_end.x, local_origin.x, self.cell_size.x) as isize;
        let end_cy = cell_coord(p_end.z, local_origin.y, self.cell_size.y) as isize;

        let dir_x = ray.direction.x;
        let dir_z = ray.direction.z;
        let step_x: isize = if dir_x > 1e-7 {
            1
        } else if dir_x < -1e-7 {
            -1
        } else {
            0
        };
        let step_z: isize = if dir_z > 1e-7 {
            1
        } else if dir_z < -1e-7 {
            -1
        } else {
            0
        };

        let mut t_max_x = if step_x != 0 {
            let next_x = local_origin.x
                + (cx + if step_x > 0 { 1 } else { 0 }) as f32 * self.cell_size.x;
            (next_x - ray.origin.x) / dir_x
        } else {
            f32::MAX
        };
        let mut t_max_z = if step_z != 0 {
            let next_z = local_origin.y
                + (cy + if step_z > 0 { 1 } else { 0 }) as f32 * self.cell_size.y;
            (next_z - ray.origin.z) / dir_z
        } else {
            f32::MAX
        };

        let t_delta_x = if step_x != 0 {
            (self.cell_size.x / dir_x).abs()
        } else {
            f32::MAX
        };
        let t_delta_z = if step_z != 0 {
            (self.cell_size.y / dir_z).abs()
        } else {
            f32::MAX
        };

        let local_ray = Ray3d::new(ray.origin - self.tile_origin, ray.direction);
        let mut best: Option<(u32, f32)> = None;

        // 2D DDA over the 16x16 grid; at most 2 * GRID_DIM steps.
        for _ in 0..(GRID_DIM * 2 + 2) {
            if cx >= 0 && cy >= 0 && (cx as usize) < GRID_DIM && (cy as usize) < GRID_DIM {
                for &idx in self.cell_slice(cx as usize, cy as usize) {
                    let e = &self.entries[idx as usize];
                    if let Some((hit_t, _)) =
                        ray_aabb_3d(local_ray, e.min - Vec3::splat(0.04), e.max + Vec3::splat(0.04))
                    {
                        if best.is_none_or(|(_, bt)| hit_t < bt) {
                            best = Some((e.bin, hit_t));
                        }
                    }
                }
            }

            if (cx == end_cx && cy == end_cy)
                || best.is_some_and(|(_, bt)| bt < t_max_x.min(t_max_z))
            {
                break;
            }

            if t_max_x < t_max_z {
                cx += step_x;
                t_max_x += t_delta_x;
            } else {
                cy += step_z;
                t_max_z += t_delta_z;
            }
        }

        best
    }
}

/// Global registry of loaded per-tile spatial grids.
#[derive(Resource, Default)]
pub struct BuildingSpatialGrid {
    pub tiles: HashMap<TileCoord, TileSpatialGrid>,
}

impl BuildingSpatialGrid {
    pub fn insert_tile(&mut self, grid: TileSpatialGrid) {
        self.tiles.insert(grid.coord, grid);
    }

    pub fn remove_tile(&mut self, coord: &TileCoord) {
        self.tiles.remove(coord);
    }

    pub fn clear(&mut self) {
        self.tiles.clear();
    }

    /// O(1) 2D building lookup at `world_pos` across active loaded tiles overlapping the point.
    pub fn pick_2d_in_tiles(
        &self,
        world_pos: Vec2,
        active_tiles: Option<&HashSet<TileCoord>>,
    ) -> Option<u32> {
        let mut best: Option<(u32, f32)> = None;
        for tile in self.tiles.values() {
            if active_tiles.is_some_and(|set| !set.contains(&tile.coord)) {
                continue;
            }
            if let Some((bin, dist)) = tile.pick_2d_local(world_pos) {
                if best.is_none_or(|(_, bd)| dist < bd) {
                    best = Some((bin, dist));
                }
            }
        }
        best.map(|(bin, _)| bin)
    }

    /// O(1) 2D building lookup across all loaded tiles overlapping `world_pos`.
    #[allow(dead_code)]
    pub fn pick_2d(&self, world_pos: Vec2) -> Option<u32> {
        self.pick_2d_in_tiles(world_pos, None)
    }

    /// O(1) 3D building ray pick via slab test + 2D DDA grid traversal across active tiles.
    pub fn pick_ray_3d_in_tiles(
        &self,
        ray: Ray3d,
        active_tiles: Option<&HashSet<TileCoord>>,
    ) -> Option<u32> {
        let mut best: Option<(u32, f32)> = None;
        for tile in self.tiles.values() {
            if active_tiles.is_some_and(|set| !set.contains(&tile.coord)) {
                continue;
            }
            if let Some((bin, dist)) = tile.pick_ray_3d(ray) {
                if best.is_none_or(|(_, bd)| dist < bd) {
                    best = Some((bin, dist));
                }
            }
        }
        best.map(|(bin, _)| bin)
    }

    /// O(1) 3D building ray pick via slab test + 2D DDA grid traversal.
    #[allow(dead_code)]
    pub fn pick_ray_3d(&self, ray: Ray3d) -> Option<u32> {
        self.pick_ray_3d_in_tiles(ray, None)
    }

    /// Collects all unique BINs whose center projects inside the screen viewport rect `[min, max]`.
    pub fn collect_in_viewport_rect(
        &self,
        camera: &Camera,
        cam_tf: &GlobalTransform,
        min: Vec2,
        max: Vec2,
        mode: RenderMode,
        active_tiles: Option<&HashSet<TileCoord>>,
        out_bins: &mut Vec<u32>,
    ) {
        out_bins.clear();
        for tile in self.tiles.values() {
            if active_tiles.is_some_and(|set| !set.contains(&tile.coord)) {
                continue;
            }
            // Coarse tile frustum check using the 4 corners of the tile bounds.
            let corners = [
                tile.bounds_min,
                Vec2::new(tile.bounds_max.x, tile.bounds_min.y),
                tile.bounds_max,
                Vec2::new(tile.bounds_min.x, tile.bounds_max.y),
            ];
            let mut tile_smin = Vec2::splat(f32::MAX);
            let mut tile_smax = Vec2::splat(f32::MIN);
            let mut all_in_front = true;

            for c in corners {
                for y in if mode == RenderMode::Mode2D {
                    [0.0, 0.0]
                } else {
                    [0.0, tile.max_y]
                } {
                    let wp = if mode == RenderMode::Mode2D {
                        Vec3::new(c.x, c.y, 6.0)
                    } else {
                        Vec3::new(c.x, y, c.y)
                    };
                    if let Ok(sp) = camera.world_to_viewport(cam_tf, wp) {
                        tile_smin = tile_smin.min(sp);
                        tile_smax = tile_smax.max(sp);
                    } else {
                        all_in_front = false;
                    }
                }
            }

            if all_in_front
                && (tile_smax.x < min.x
                    || tile_smin.x > max.x
                    || tile_smax.y < min.y
                    || tile_smin.y > max.y)
            {
                continue;
            }

            for e in &tile.entries {
                let world_center = tile.tile_origin + e.center;
                if let Ok(sp) = camera.world_to_viewport(cam_tf, world_center) {
                    if sp.x >= min.x && sp.x <= max.x && sp.y >= min.y && sp.y <= max.y {
                        out_bins.push(e.bin);
                    }
                }
            }
        }
        out_bins.sort_unstable();
        out_bins.dedup();
    }

    /// Patches `Mesh::ATTRIBUTE_COLOR` in-place on all loaded tiles containing `bin`.
    pub fn recolor_building(
        &self,
        bin: u32,
        linear_color: LinearRgba,
        meshes: &mut Assets<Mesh>,
    ) {
        let f32_col = linear_color.to_f32_array();
        let u8_col = [
            (f32_col[0].clamp(0.0, 1.0) * 255.0).round() as u8,
            (f32_col[1].clamp(0.0, 1.0) * 255.0).round() as u8,
            (f32_col[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            (f32_col[3].clamp(0.0, 1.0) * 255.0).round() as u8,
        ];

        for tile in self.tiles.values() {
            let matches = tile.find_by_bin(bin);
            if matches.is_empty() {
                continue;
            }
            let Some(mut mesh) = meshes.get_mut(&tile.mesh_handle) else {
                continue;
            };
            let Some(colors) = mesh.attribute_mut(Mesh::ATTRIBUTE_COLOR) else {
                continue;
            };
            match colors {
                VertexAttributeValues::Unorm8x4(vals) => {
                    for &(_, idx) in matches {
                        let e = &tile.entries[idx as usize];
                        let end = (e.vert_end as usize).min(vals.len());
                        for c in &mut vals[e.vert_start as usize..end] {
                            *c = u8_col;
                        }
                    }
                }
                VertexAttributeValues::Float32x4(vals) => {
                    for &(_, idx) in matches {
                        let e = &tile.entries[idx as usize];
                        let end = (e.vert_end as usize).min(vals.len());
                        for c in &mut vals[e.vert_start as usize..end] {
                            *c = f32_col;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    /// Extracts exact triangles for all buildings in `bins` across loaded tiles (or `active_tiles`
    /// if provided) into a single world-space highlight mesh, avoiding Z-fighting via normal
    /// inflation (`inflate` in 3D) or an explicit `z_override` (in 2D).
    pub fn build_overlay_mesh_in_tiles(
        &self,
        bins: &[u32],
        active_tiles: Option<&HashSet<TileCoord>>,
        meshes: &Assets<Mesh>,
        inflate: f32,
        z_override: Option<f32>,
    ) -> Option<Mesh> {
        if bins.is_empty() || active_tiles.is_some_and(|set| set.is_empty()) {
            return None;
        }

        let mut out_pos: Vec<[f32; 3]> = Vec::new();
        let mut out_norm: Vec<[f32; 3]> = Vec::new();
        let mut out_idx: Vec<u32> = Vec::new();

        for tile in self.tiles.values() {
            if active_tiles.is_some_and(|set| !set.contains(&tile.coord)) {
                continue;
            }
            let Some(src_mesh) = meshes.get(&tile.mesh_handle) else {
                continue;
            };
            let Some(VertexAttributeValues::Float32x3(src_pos)) =
                src_mesh.attribute(Mesh::ATTRIBUTE_POSITION)
            else {
                continue;
            };
            let Some(VertexAttributeValues::Float32x3(src_norm)) =
                src_mesh.attribute(Mesh::ATTRIBUTE_NORMAL)
            else {
                continue;
            };
            let Some(src_indices) = src_mesh.indices() else {
                continue;
            };

            let origin = tile.tile_origin;
            for &bin in bins {
                for &(_, idx) in tile.find_by_bin(bin) {
                    let e = &tile.entries[idx as usize];
                    let v_start = e.vert_start as usize;
                    let v_end = (e.vert_end as usize).min(src_pos.len());
                    if v_start >= v_end {
                        continue;
                    }
                    let out_base = out_pos.len() as u32;

                    for vi in v_start..v_end {
                        let p = src_pos[vi];
                        let n = src_norm[vi];
                        if let Some(z) = z_override {
                            out_pos.push([origin.x + p[0], origin.y + p[1], z]);
                        } else {
                            out_pos.push([
                                origin.x + p[0] + n[0] * inflate,
                                origin.y + p[1] + n[1] * inflate,
                                origin.z + p[2] + n[2] * inflate,
                            ]);
                        }
                        out_norm.push(n);
                    }

                    let i_start = e.index_start as usize;
                    let i_end = e.index_end as usize;
                    match src_indices {
                        Indices::U16(ind) => {
                            let end = i_end.min(ind.len());
                            for &i in &ind[i_start..end] {
                                out_idx.push(out_base + (i as u32 - e.vert_start));
                            }
                        }
                        Indices::U32(ind) => {
                            let end = i_end.min(ind.len());
                            for &i in &ind[i_start..end] {
                                out_idx.push(out_base + (i - e.vert_start));
                            }
                        }
                    }
                }
            }
        }

        if out_idx.is_empty() {
            return None;
        }

        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::RENDER_WORLD,
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, out_pos);
        mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, out_norm);
        mesh.insert_indices(Indices::U32(out_idx));
        mesh.compress_indices();
        Some(mesh)
    }

    #[allow(dead_code)]
    pub fn build_overlay_mesh(
        &self,
        bins: &[u32],
        meshes: &Assets<Mesh>,
        inflate: f32,
        z_override: Option<f32>,
    ) -> Option<Mesh> {
        self.build_overlay_mesh_in_tiles(bins, None, meshes, inflate, z_override)
    }

    /// Computes the world-space tile root offset matching `MapConfig::tile_world_offset`
    /// and 2D/3D layout conventions.
    pub fn tile_origin_for_mode(config: &MapConfig, coord: TileCoord, mode: RenderMode) -> Vec3 {
        let off = config.tile_world_offset(coord);
        if mode == RenderMode::Mode2D {
            Vec3::new(off.x, -off.z, 0.0)
        } else {
            off
        }
    }
}

#[inline]
fn cell_coord(val: f32, origin: f32, cell_size: f32) -> usize {
    let raw = ((val - origin) / cell_size).floor() as isize;
    raw.clamp(0, (GRID_DIM - 1) as isize) as usize
}

/// Slab ray-AABB intersection returning `(t_enter, t_exit)` when hit in front of ray origin.
#[inline]
pub fn ray_aabb_3d(ray: Ray3d, min: Vec3, max: Vec3) -> Option<(f32, f32)> {
    let mut t_enter = 0.0f32;
    let mut t_exit = f32::MAX;

    let orig = [ray.origin.x, ray.origin.y, ray.origin.z];
    let dir = [ray.direction.x, ray.direction.y, ray.direction.z];
    let bmin = [min.x, min.y, min.z];
    let bmax = [max.x, max.y, max.z];

    for i in 0..3 {
        if dir[i].abs() < 1e-8 {
            if orig[i] < bmin[i] || orig[i] > bmax[i] {
                return None;
            }
        } else {
            let inv = 1.0 / dir[i];
            let mut t0 = (bmin[i] - orig[i]) * inv;
            let mut t1 = (bmax[i] - orig[i]) * inv;
            if t0 > t1 {
                std::mem::swap(&mut t0, &mut t1);
            }
            t_enter = t_enter.max(t0);
            t_exit = t_exit.min(t1);
            if t_exit < t_enter {
                return None;
            }
        }
    }

    Some((t_enter, t_exit))
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::mesh::AttributeQuantization;

    #[test]
    fn spatial_grid_2d_and_3d_ray_pick_and_recolor() {
        let coord = TileCoord::new(14, 4822, 6160);
        let entries = vec![
            BuildingEntry {
                bin: 101,
                min: Vec3::new(-10.0, 0.0, -10.0),
                max: Vec3::new(-6.0, 4.0, -6.0),
                center: Vec3::new(-8.0, 2.0, -8.0),
                vert_start: 0,
                vert_end: 3,
                index_start: 0,
                index_end: 3,
            },
            BuildingEntry {
                bin: 202,
                min: Vec3::new(10.0, 0.0, 10.0),
                max: Vec3::new(14.0, 6.0, 14.0),
                center: Vec3::new(12.0, 3.0, 12.0),
                vert_start: 3,
                vert_end: 6,
                index_start: 3,
                index_end: 6,
            },
        ];

        // 3D grid test
        let mut meshes = Assets::<Mesh>::default();
        let mut mesh = Mesh::new(
            PrimitiveTopology::TriangleList,
            RenderAssetUsages::MAIN_WORLD,
        );
        mesh.insert_attribute(
            Mesh::ATTRIBUTE_POSITION,
            vec![
                [-10.0, 4.0, -10.0],
                [-6.0, 4.0, -6.0],
                [-10.0, 4.0, -6.0],
                [10.0, 6.0, 10.0],
                [14.0, 6.0, 14.0],
                [10.0, 6.0, 14.0],
            ],
        );
        mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, vec![[0.0, 1.0, 0.0]; 6]);
        mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, vec![[1.0, 1.0, 1.0, 1.0]; 6]);
        let _ = mesh.quantize_colors(AttributeQuantization::Unorm8);
        mesh.insert_indices(Indices::U32(vec![0, 1, 2, 3, 4, 5]));
        mesh.compress_indices();
        let handle = meshes.add(mesh);

        let mut tile_3d = TileSpatialGrid::build(coord, Vec3::ZERO, false, entries.clone());
        tile_3d.mesh_handle = handle.clone();

        let mut grid = BuildingSpatialGrid::default();
        grid.insert_tile(tile_3d);

        let ray_hit = Ray3d::new(Vec3::new(-8.0, 20.0, -8.0), Dir3::NEG_Y);
        assert_eq!(grid.pick_ray_3d(ray_hit), Some(101));
        let ray_miss = Ray3d::new(Vec3::new(0.0, 20.0, 0.0), Dir3::NEG_Y);
        assert_eq!(grid.pick_ray_3d(ray_miss), None);

        // Recolor BIN 202 and verify only vertices 3..6 change
        grid.recolor_building(202, LinearRgba::new(0.0, 1.0, 0.5, 1.0), &mut meshes);
        let patched = meshes.get(&handle).unwrap();
        let Some(VertexAttributeValues::Unorm8x4(cols)) = patched.attribute(Mesh::ATTRIBUTE_COLOR)
        else {
            panic!("expected Unorm8x4 colors");
        };
        assert_eq!(cols[0], [255, 255, 255, 255]);
        assert_eq!(cols[3], [0, 255, 128, 255]);

        // Extract overlay mesh for BIN 101
        let overlay = grid.build_overlay_mesh(&[101], &meshes, 0.02, None).unwrap();
        assert_eq!(overlay.count_vertices(), 3);

        // 2D grid test
        let entries_2d = vec![BuildingEntry {
            bin: 303,
            min: Vec3::new(2.0, 4.0, 0.0),
            max: Vec3::new(6.0, 8.0, 0.0),
            center: Vec3::new(4.0, 6.0, 0.0),
            vert_start: 0,
            vert_end: 0,
            index_start: 0,
            index_end: 0,
        }];
        let tile_2d = TileSpatialGrid::build(coord, Vec3::new(100.0, 200.0, 0.0), true, entries_2d);
        let mut grid_2d = BuildingSpatialGrid::default();
        grid_2d.insert_tile(tile_2d);
        assert_eq!(grid_2d.pick_2d(Vec2::new(104.0, 206.0)), Some(303));
        assert_eq!(grid_2d.pick_2d(Vec2::new(100.0, 200.0)), None);
    }
}
