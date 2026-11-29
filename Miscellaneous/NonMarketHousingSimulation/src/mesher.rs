//! Geometry to CPU mesh data conversion (triangulation and wall extrusion).

use bevy::asset::RenderAssetUsages;
use bevy::mesh::{AttributeQuantization, Indices, PrimitiveTopology};
use bevy::prelude::*;
use geo_types::{Coord, Geometry, LineString, MultiPolygon, Polygon};

// Reusable scratch buffer

/// Reusable scratch allocations for `earcutr` triangulation across all features
/// in a tile, avoiding per-polygon `Vec` heap allocations.
#[derive(Debug, Default)]
pub struct EarcutScratch {
    pub flat: Vec<f64>,
    pub hole_indices: Vec<usize>,
}

// Raw mesh data

#[derive(Debug, Clone, Default)]
pub struct MeshData {
    pub positions: Vec<[f32; 3]>,
    pub normals: Vec<[f32; 3]>,
    pub colors: Vec<[f32; 4]>,
    pub indices: Vec<u32>,
}

impl MeshData {
    pub fn is_empty(&self) -> bool {
        self.indices.is_empty()
    }

    pub fn into_bevy_mesh(
        self,
        include_colors: bool,
        usages: RenderAssetUsages,
        quantize_colors: bool,
    ) -> Mesh {
        let mut mesh = Mesh::new(PrimitiveTopology::TriangleList, usages);
        mesh.insert_attribute(Mesh::ATTRIBUTE_POSITION, self.positions);
        mesh.insert_attribute(Mesh::ATTRIBUTE_NORMAL, self.normals);
        if include_colors && !self.colors.is_empty() {
            mesh.insert_attribute(Mesh::ATTRIBUTE_COLOR, self.colors);
            if quantize_colors {
                let _ = mesh.quantize_colors(AttributeQuantization::Unorm8);
            }
        }
        mesh.insert_indices(Indices::U32(self.indices));
        mesh.compress_indices();
        mesh
    }
}

// Coordinate helpers

pub const TILE_HALF: f32 = 2048.0;

#[inline]
pub fn mvt_to_xz(x: f32, y: f32, scale: f32) -> (f32, f32) {
    ((x - TILE_HALF) * scale, (y - TILE_HALF) * scale)
}

#[inline]
pub fn mvt_to_xy(x: f32, y: f32, scale: f32) -> (f32, f32) {
    ((x - TILE_HALF) * scale, -(y - TILE_HALF) * scale)
}

// Main geometry dispatch

/// Appends 3D geometry directly into `out`. Returns `true` if any triangles were added.
pub fn append_geometry_to_mesh(
    geom: &Geometry<f32>,
    scale: f32,
    base_height: f32,
    extrude_top: Option<f32>,
    line_width: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) -> bool {
    let before = out.indices.len();
    match geom {
        Geometry::LineString(ls) => append_line(ls, scale, base_height, line_width, color, out),
        Geometry::MultiLineString(mls) => {
            for ls in &mls.0 {
                append_line(ls, scale, base_height, line_width, color, out);
            }
        }
        Geometry::Polygon(poly) => {
            if let Some(top) = extrude_top {
                append_extruded_polygon(poly, scale, base_height, top, color, scratch, out);
            } else {
                append_flat_polygon(poly, scale, base_height, color, scratch, out);
            }
        }
        Geometry::MultiPolygon(mp) => {
            if let Some(top) = extrude_top {
                append_extruded_multipolygon(mp, scale, base_height, top, color, scratch, out);
            } else {
                append_flat_multipolygon(mp, scale, base_height, color, scratch, out);
            }
        }
        _ => {}
    }
    out.indices.len() > before
}

/// Appends 2D geometry directly into `out`. Returns `true` if any triangles were added.
pub fn append_geometry_to_mesh_2d(
    geom: &Geometry<f32>,
    scale: f32,
    z_depth: f32,
    line_width: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) -> bool {
    let before = out.indices.len();
    match geom {
        Geometry::LineString(ls) => append_line_2d(ls, scale, z_depth, line_width, color, out),
        Geometry::MultiLineString(mls) => {
            for ls in &mls.0 {
                append_line_2d(ls, scale, z_depth, line_width, color, out);
            }
        }
        Geometry::Polygon(poly) => {
            append_flat_polygon_2d(poly, scale, z_depth, color, scratch, out);
        }
        Geometry::MultiPolygon(mp) => {
            append_flat_multipolygon_2d(mp, scale, z_depth, color, scratch, out);
        }
        _ => {}
    }
    out.indices.len() > before
}

// Lines (extruded quads)

pub fn append_line(
    ls: &LineString<f32>,
    scale: f32,
    height: f32,
    width: f32,
    color: [f32; 4],
    out: &mut MeshData,
) {
    let coords = &ls.0;
    if coords.len() < 2 {
        return;
    }
    let segs = coords.len() - 1;
    out.positions.reserve(segs * 4);
    out.normals.reserve(segs * 4);
    out.colors.reserve(segs * 4);
    out.indices.reserve(segs * 6);

    let up = [0.0f32, 1.0, 0.0];
    let half_w = width * 0.5;
    for window in coords.windows(2) {
        let (ax, az) = mvt_to_xz(window[0].x, window[0].y, scale);
        let (bx, bz) = mvt_to_xz(window[1].x, window[1].y, scale);
        let dx = bx - ax;
        let dz = bz - az;
        let len = (dx * dx + dz * dz).sqrt();
        if len < 1e-6 {
            continue;
        }
        let px = (-dz / len) * half_w;
        let pz = (dx / len) * half_w;
        let base = out.positions.len() as u32;
        out.positions.extend_from_slice(&[
            [ax - px, height, az - pz],
            [ax + px, height, az + pz],
            [bx + px, height, bz + pz],
            [bx - px, height, bz - pz],
        ]);
        out.normals.extend_from_slice(&[up; 4]);
        out.colors.extend_from_slice(&[color; 4]);
        out.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }
}

pub fn append_line_2d(
    ls: &LineString<f32>,
    scale: f32,
    z_depth: f32,
    width: f32,
    color: [f32; 4],
    out: &mut MeshData,
) {
    let coords = &ls.0;
    if coords.len() < 2 {
        return;
    }
    let segs = coords.len() - 1;
    out.positions.reserve(segs * 4);
    out.normals.reserve(segs * 4);
    out.colors.reserve(segs * 4);
    out.indices.reserve(segs * 6);

    let up = [0.0f32, 0.0, 1.0];
    let half_w = width * 0.5;
    for window in coords.windows(2) {
        let (ax, ay) = mvt_to_xy(window[0].x, window[0].y, scale);
        let (bx, by) = mvt_to_xy(window[1].x, window[1].y, scale);
        let dx = bx - ax;
        let dy = by - ay;
        let len = (dx * dx + dy * dy).sqrt();
        if len < 1e-6 {
            continue;
        }
        let px = (-dy / len) * half_w;
        let py = (dx / len) * half_w;
        let base = out.positions.len() as u32;
        out.positions.extend_from_slice(&[
            [ax - px, ay - py, z_depth],
            [ax + px, ay + py, z_depth],
            [bx + px, by + py, z_depth],
            [bx - px, by - py, z_depth],
        ]);
        out.normals.extend_from_slice(&[up; 4]);
        out.colors.extend_from_slice(&[color; 4]);
        // CCW winding in XY when viewed from +Z.
        out.indices
            .extend_from_slice(&[base, base + 2, base + 1, base, base + 3, base + 2]);
    }
}

// Polygons

pub fn append_flat_polygon(
    poly: &Polygon<f32>,
    scale: f32,
    height: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    triangulate_ring(poly, scale, height, [0.0, 1.0, 0.0], color, false, scratch, out);
}

pub fn append_flat_multipolygon(
    mp: &MultiPolygon<f32>,
    scale: f32,
    height: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    for poly in &mp.0 {
        append_flat_polygon(poly, scale, height, color, scratch, out);
    }
}

pub fn append_flat_polygon_2d(
    poly: &Polygon<f32>,
    scale: f32,
    z_depth: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    triangulate_ring(poly, scale, z_depth, [0.0, 0.0, 1.0], color, true, scratch, out);
}

pub fn append_flat_multipolygon_2d(
    mp: &MultiPolygon<f32>,
    scale: f32,
    z_depth: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    for poly in &mp.0 {
        append_flat_polygon_2d(poly, scale, z_depth, color, scratch, out);
    }
}

/// Appends a tile-sized ground quad centered at `(0, 0)` covering `[-TILE_HALF * scale, +TILE_HALF * scale]`
/// so land tiles have a continuous base surface underneath roads, parks, water, and buildings.
pub fn append_tile_ground_quad(
    scale: f32,
    plane_val: f32,
    color: [f32; 4],
    is_2d: bool,
    out: &mut MeshData,
) {
    let half = TILE_HALF * scale;
    let base = out.positions.len() as u32;
    if is_2d {
        out.positions.extend_from_slice(&[
            [-half, -half, plane_val],
            [half, -half, plane_val],
            [half, half, plane_val],
            [-half, half, plane_val],
        ]);
        out.normals.extend_from_slice(&[[0.0, 0.0, 1.0]; 4]);
        out.colors.extend_from_slice(&[color; 4]);
        out.indices
            .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    } else {
        out.positions.extend_from_slice(&[
            [-half, plane_val, -half],
            [half, plane_val, -half],
            [half, plane_val, half],
            [-half, plane_val, half],
        ]);
        out.normals.extend_from_slice(&[[0.0, 1.0, 0.0]; 4]);
        out.colors.extend_from_slice(&[color; 4]);
        out.indices
            .extend_from_slice(&[base, base + 2, base + 1, base, base + 3, base + 2]);
    }
}

// Extruded polygon for buildings

pub fn append_extruded_polygon(
    poly: &Polygon<f32>,
    scale: f32,
    min_h: f32,
    max_h: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    triangulate_ring(poly, scale, max_h, [0.0, 1.0, 0.0], color, false, scratch, out);
    append_walls(&poly.exterior().0, scale, min_h, max_h, color, false, out);
    for hole in poly.interiors() {
        append_walls(&hole.0, scale, min_h, max_h, color, true, out);
    }
}

pub fn append_extruded_multipolygon(
    mp: &MultiPolygon<f32>,
    scale: f32,
    min_h: f32,
    max_h: f32,
    color: [f32; 4],
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    for poly in &mp.0 {
        append_extruded_polygon(poly, scale, min_h, max_h, color, scratch, out);
    }
}

// Internals

#[inline]
fn unique_ring_len(coords: &[Coord<f32>]) -> usize {
    let n = coords.len();
    if n > 2
        && (coords[0].x - coords[n - 1].x).abs() < 1e-4
        && (coords[0].y - coords[n - 1].y).abs() < 1e-4
    {
        n - 1
    } else {
        n
    }
}

#[inline]
fn cross_2d(a: Coord<f32>, b: Coord<f32>, c: Coord<f32>) -> f32 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

#[inline]
fn push_ring_vertex(
    c: Coord<f32>,
    scale: f32,
    plane_val: f32,
    normal: [f32; 3],
    color: [f32; 4],
    is_2d: bool,
    out: &mut MeshData,
) {
    if is_2d {
        let (wx, wy) = mvt_to_xy(c.x, c.y, scale);
        out.positions.push([wx, wy, plane_val]);
    } else {
        let (wx, wz) = mvt_to_xz(c.x, c.y, scale);
        out.positions.push([wx, plane_val, wz]);
    }
    out.normals.push(normal);
    out.colors.push(color);
}

fn triangulate_ring(
    poly: &Polygon<f32>,
    scale: f32,
    plane_val: f32,
    normal: [f32; 3],
    color: [f32; 4],
    is_2d: bool,
    scratch: &mut EarcutScratch,
    out: &mut MeshData,
) {
    let ext = &poly.exterior().0;
    let ext_len = unique_ring_len(ext);
    if ext_len < 3 {
        return;
    }

    // Fast paths for triangles and convex quads without earcutr overhead.
    if poly.interiors().is_empty() {
        if ext_len == 3 {
            let c = cross_2d(ext[0], ext[1], ext[2]);
            if c.abs() < 1e-7 {
                return;
            }
            let base = out.positions.len() as u32;
            for pt in &ext[..3] {
                push_ring_vertex(*pt, scale, plane_val, normal, color, is_2d, out);
            }
            if c > 0.0 {
                out.indices.extend_from_slice(&[base, base + 2, base + 1]);
            } else {
                out.indices.extend_from_slice(&[base, base + 1, base + 2]);
            }
            return;
        }
        if ext_len == 4 {
            let c0 = cross_2d(ext[0], ext[1], ext[2]);
            let c1 = cross_2d(ext[1], ext[2], ext[3]);
            let c2 = cross_2d(ext[2], ext[3], ext[0]);
            let c3 = cross_2d(ext[3], ext[0], ext[1]);
            let all_pos = c0 > 1e-7 && c1 > 1e-7 && c2 > 1e-7 && c3 > 1e-7;
            let all_neg = c0 < -1e-7 && c1 < -1e-7 && c2 < -1e-7 && c3 < -1e-7;
            if all_pos || all_neg {
                let base = out.positions.len() as u32;
                for pt in &ext[..4] {
                    push_ring_vertex(*pt, scale, plane_val, normal, color, is_2d, out);
                }
                if all_pos {
                    out.indices.extend_from_slice(&[
                        base,
                        base + 2,
                        base + 1,
                        base,
                        base + 3,
                        base + 2,
                    ]);
                } else {
                    out.indices.extend_from_slice(&[
                        base,
                        base + 1,
                        base + 2,
                        base,
                        base + 2,
                        base + 3,
                    ]);
                }
                return;
            }
        }
    }

    scratch.flat.clear();
    scratch.hole_indices.clear();

    for c in &ext[..ext_len] {
        scratch.flat.push(c.x as f64);
        scratch.flat.push(c.y as f64);
    }
    for hole in poly.interiors() {
        let h_coords = &hole.0;
        let h_len = unique_ring_len(h_coords);
        if h_len < 3 {
            continue;
        }
        scratch.hole_indices.push(scratch.flat.len() / 2);
        for c in &h_coords[..h_len] {
            scratch.flat.push(c.x as f64);
            scratch.flat.push(c.y as f64);
        }
    }

    let n_verts = scratch.flat.len() / 2;
    if n_verts < 3 {
        return;
    }
    let tri_idx = match earcutr::earcut(&scratch.flat, &scratch.hole_indices, 2) {
        Ok(v) if !v.is_empty() => v,
        _ => return,
    };

    let base = out.positions.len() as u32;
    out.positions.reserve(n_verts);
    out.normals.reserve(n_verts);
    out.colors.reserve(n_verts);
    for i in 0..n_verts {
        let pt = Coord {
            x: scratch.flat[i * 2] as f32,
            y: scratch.flat[i * 2 + 1] as f32,
        };
        push_ring_vertex(pt, scale, plane_val, normal, color, is_2d, out);
    }

    // MVT exteriors are CW and earcut emits CW-oriented triangles in MVT (x,y),
    // which map to -Y (3D) or -Z (2D) normals unless each triangle is reversed.
    out.indices.reserve(tri_idx.len());
    for tri in tri_idx.chunks_exact(3) {
        out.indices.push(base + tri[2] as u32);
        out.indices.push(base + tri[1] as u32);
        out.indices.push(base + tri[0] as u32);
    }
}

#[inline]
fn ring_signed_area(coords: &[Coord<f32>]) -> f32 {
    let n = coords.len();
    let mut area = 0.0f32;
    for i in 0..n {
        let a = coords[i];
        let b = coords[(i + 1) % n];
        area += a.x * b.y - b.x * a.y;
    }
    area * 0.5
}

fn append_walls(
    coords: &[Coord<f32>],
    scale: f32,
    min_h: f32,
    max_h: f32,
    color: [f32; 4],
    is_hole: bool,
    out: &mut MeshData,
) {
    let end = unique_ring_len(coords);
    if end < 2 {
        return;
    }

    let area = ring_signed_area(&coords[..end]);
    let flip = if is_hole { area > 0.0 } else { area < 0.0 };

    out.positions.reserve(end * 4);
    out.normals.reserve(end * 4);
    out.colors.reserve(end * 4);
    out.indices.reserve(end * 6);

    for i in 0..end {
        let a = coords[i];
        let b = coords[(i + 1) % end];
        let (ax, az) = mvt_to_xz(a.x, a.y, scale);
        let (bx, bz) = mvt_to_xz(b.x, b.y, scale);
        let dx = bx - ax;
        let dz = bz - az;
        let len = (dx * dx + dz * dz).sqrt();
        if len < 1e-6 {
            continue;
        }
        let sign = if flip { -1.0 } else { 1.0 };
        let (nx, nz) = ((dz / len) * sign, (-dx / len) * sign);
        let base = out.positions.len() as u32;
        out.positions.extend_from_slice(&[
            [ax, min_h, az],
            [bx, min_h, bz],
            [bx, max_h, bz],
            [ax, max_h, az],
        ]);
        let wn = [nx, 0.0, nz];
        out.normals.extend_from_slice(&[wn; 4]);
        out.colors.extend_from_slice(&[color; 4]);
        if flip {
            out.indices
                .extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
        } else {
            out.indices
                .extend_from_slice(&[base, base + 2, base + 1, base, base + 3, base + 2]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy::mesh::VertexAttributeValues;

    fn assert_tri_normal_direction(out: &MeshData, expected_axis_sign: Vec3) {
        assert!(!out.indices.is_empty());
        for tri in out.indices.chunks_exact(3) {
            let a = Vec3::from(out.positions[tri[0] as usize]);
            let b = Vec3::from(out.positions[tri[1] as usize]);
            let c = Vec3::from(out.positions[tri[2] as usize]);
            let n = (b - a).cross(c - a);
            assert!(
                n.dot(expected_axis_sign) > 0.0,
                "Expected normal along {:?}, got {:?}",
                expected_axis_sign,
                n
            );
        }
    }

    #[test]
    fn extruded_polygon_quad_and_earcut_emit_upward_roofs_and_outward_walls() {
        // CW in MVT (x-right, y-down) square -> fast-path 4-vertex convex quad
        let quad = Polygon::new(
            LineString::from(vec![
                Coord { x: 100.0, y: 100.0 },
                Coord { x: 200.0, y: 100.0 },
                Coord { x: 200.0, y: 200.0 },
                Coord { x: 100.0, y: 200.0 },
                Coord { x: 100.0, y: 100.0 },
            ]),
            vec![],
        );
        let mut scratch = EarcutScratch::default();
        let mut roof = MeshData::default();
        append_flat_polygon(&quad, 0.02, 1.0, [1.0; 4], &mut scratch, &mut roof);
        assert_eq!(roof.positions.len(), 4); // closing duplicate stripped
        assert_tri_normal_direction(&roof, Vec3::Y);

        // Concave L-shape -> earcutr fallback
        let l_shape = Polygon::new(
            LineString::from(vec![
                Coord { x: 0.0, y: 0.0 },
                Coord { x: 200.0, y: 0.0 },
                Coord { x: 200.0, y: 100.0 },
                Coord { x: 100.0, y: 100.0 },
                Coord { x: 100.0, y: 200.0 },
                Coord { x: 0.0, y: 200.0 },
                Coord { x: 0.0, y: 0.0 },
            ]),
            vec![],
        );
        let mut extruded = MeshData::default();
        append_extruded_polygon(&l_shape, 0.02, 0.0, 2.0, [1.0; 4], &mut scratch, &mut extruded);
        for tri in extruded.indices.chunks_exact(3) {
            let a = Vec3::from(extruded.positions[tri[0] as usize]);
            let b = Vec3::from(extruded.positions[tri[1] as usize]);
            let c = Vec3::from(extruded.positions[tri[2] as usize]);
            let geom_n = (b - a).cross(c - a);
            let stored_n = Vec3::from(extruded.normals[tri[0] as usize]);
            assert!(geom_n.dot(stored_n) > 0.0);
        }
    }

    #[test]
    fn geometry_2d_polygons_and_lines_emit_plus_z_winding() {
        let poly = Polygon::new(
            LineString::from(vec![
                Coord { x: 10.0, y: 10.0 },
                Coord { x: 50.0, y: 10.0 },
                Coord { x: 50.0, y: 50.0 },
                Coord { x: 10.0, y: 50.0 },
                Coord { x: 10.0, y: 10.0 },
            ]),
            vec![],
        );
        let mut scratch = EarcutScratch::default();
        let mut out = MeshData::default();
        append_flat_polygon_2d(&poly, 0.02, 0.0, [1.0; 4], &mut scratch, &mut out);
        assert_tri_normal_direction(&out, Vec3::Z);

        let ls = LineString::from(vec![Coord { x: 0.0, y: 0.0 }, Coord { x: 100.0, y: 0.0 }]);
        let mut line_out = MeshData::default();
        append_line_2d(&ls, 0.02, 0.0, 0.2, [1.0; 4], &mut line_out);
        assert_tri_normal_direction(&line_out, Vec3::Z);
    }

    #[test]
    fn bevy_mesh_quantizes_colors_and_compresses_indices() {
        let poly = Polygon::new(
            LineString::from(vec![
                Coord { x: 0.0, y: 0.0 },
                Coord { x: 10.0, y: 0.0 },
                Coord { x: 10.0, y: 10.0 },
                Coord { x: 0.0, y: 0.0 },
            ]),
            vec![],
        );
        let mut scratch = EarcutScratch::default();
        let mut out = MeshData::default();
        append_flat_polygon(&poly, 0.02, 0.0, [0.5, 0.25, 0.75, 1.0], &mut scratch, &mut out);
        let mesh = out.into_bevy_mesh(true, RenderAssetUsages::MAIN_WORLD, true);

        assert!(matches!(mesh.indices(), Some(Indices::U16(_))));
        assert!(matches!(
            mesh.attribute(Mesh::ATTRIBUTE_COLOR),
            Some(VertexAttributeValues::Unorm8x4(_))
        ));
    }

    #[test]
    fn ground_quad_spans_full_tile_with_plus_z_in_2d_and_plus_y_in_3d() {
        let mut out_3d = MeshData::default();
        let col = [0.11, 0.12, 0.15, 1.0];
        // Simulated z=12 scale (0.02 * 4 = 0.08 -> half = 2048 * 0.08 = 163.84)
        append_tile_ground_quad(0.08, -0.02, col, false, &mut out_3d);
        assert_eq!(out_3d.positions.len(), 4);
        assert_tri_normal_direction(&out_3d, Vec3::Y);
        let max_x = out_3d.positions.iter().map(|p| p[0]).fold(0.0f32, f32::max);
        assert!((max_x - 163.84).abs() < 1e-2);
        assert!(out_3d.positions.iter().all(|p| (p[1] - (-0.02)).abs() < 1e-5));

        let mut out_2d = MeshData::default();
        append_tile_ground_quad(0.02, 0.5, col, true, &mut out_2d);
        assert_eq!(out_2d.positions.len(), 4);
        assert_tri_normal_direction(&out_2d, Vec3::Z);
        let max_2d_x = out_2d.positions.iter().map(|p| p[0]).fold(0.0f32, f32::max);
        assert!((max_2d_x - 40.96).abs() < 1e-2);
        assert!(out_2d.positions.iter().all(|p| (p[2] - 0.5).abs() < 1e-5));
    }

    #[test]
    fn multi_hole_coastline_water_polygon_triangulates_2d_and_3d() {
        let exterior = LineString::from(vec![
            Coord { x: 0.0, y: 0.0 },
            Coord { x: 4096.0, y: 0.0 },
            Coord { x: 4096.0, y: 4096.0 },
            Coord { x: 0.0, y: 4096.0 },
            Coord { x: 0.0, y: 0.0 },
        ]);
        let island_a = LineString::from(vec![
            Coord { x: 500.0, y: 500.0 },
            Coord { x: 500.0, y: 1500.0 },
            Coord { x: 1500.0, y: 1500.0 },
            Coord { x: 1500.0, y: 500.0 },
            Coord { x: 500.0, y: 500.0 },
        ]);
        let island_b = LineString::from(vec![
            Coord { x: 2400.0, y: 2400.0 },
            Coord { x: 2400.0, y: 3400.0 },
            Coord { x: 3400.0, y: 3400.0 },
            Coord { x: 3400.0, y: 2400.0 },
            Coord { x: 2400.0, y: 2400.0 },
        ]);
        let water_poly = Polygon::new(exterior, vec![island_a, island_b]);
        let mut scratch = EarcutScratch::default();

        let mut out_3d = MeshData::default();
        append_flat_polygon(&water_poly, 0.02, 0.06, [0.38, 0.68, 0.92, 1.0], &mut scratch, &mut out_3d);
        assert!(!out_3d.indices.is_empty());
        assert_tri_normal_direction(&out_3d, Vec3::Y);

        let mut out_2d = MeshData::default();
        append_flat_polygon_2d(&water_poly, 0.02, 4.0, [0.38, 0.68, 0.92, 1.0], &mut scratch, &mut out_2d);
        assert!(!out_2d.indices.is_empty());
        assert_tri_normal_direction(&out_2d, Vec3::Z);

        // Ensure no triangulated 2D triangle centroid lands inside either cutout island hole.
        for tri in out_2d.indices.chunks_exact(3) {
            let a = Vec3::from(out_2d.positions[tri[0] as usize]);
            let b = Vec3::from(out_2d.positions[tri[1] as usize]);
            let c = Vec3::from(out_2d.positions[tri[2] as usize]);
            let cx = (a.x + b.x + c.x) / 3.0;
            let cy = (a.y + b.y + c.y) / 3.0;
            // Reverse mvt_to_world_2d: world_x = (x - 2048) * 0.02, world_y = (2048 - y) * 0.02
            let mx = cx / 0.02 + 2048.0;
            let my = 2048.0 - cy / 0.02;
            let in_island_a = mx > 510.0 && mx < 1490.0 && my > 510.0 && my < 1490.0;
            let in_island_b = mx > 2410.0 && mx < 3390.0 && my > 2410.0 && my < 3390.0;
            assert!(!in_island_a && !in_island_b, "triangle centroid leaked into island ({mx}, {my})");
        }
    }
}
