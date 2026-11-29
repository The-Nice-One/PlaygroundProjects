//! 3D orbital and 2D pan/zoom camera controllers.

use bevy::input::mouse::{MouseMotion, MouseScrollUnit, MouseWheel};
use bevy::input::touch::Touch;
use bevy::prelude::*;

use crate::components::MapCamera2d;
use crate::interaction::SelectionMode;

// Tuning constants
const CAMERA_2D_ROT_SPEED: f32 = 1.5;
const CAMERA_2D_ZOOM_MULT: f32 = 5.0;
const MIN_CAMERA_3D_DIST: f32 = 12.0;
pub const MAX_CAMERA_3D_DIST: f32 = 1100.0;

#[derive(Resource)]
pub struct CameraState {
    /// The point in world space the camera is orbiting.
    pub target: Vec3,
    /// Last camera/focus position where culling was calculated.
    pub last_cull_pos: Vec3,
    /// Last 2D zoom scale where culling was calculated.
    pub last_cull_scale: f32,
    /// Last camera view direction where culling was calculated.
    pub last_cull_dir: Vec3,
    /// Current 2D camera rotation angle in radians, where 0 = north-up.
    pub angle_2d: f32,
    /// Saved 3D orbit offset from `target` across 2D/3D toggles.
    pub orbit_offset_3d: Vec3,
}

impl Default for CameraState {
    fn default() -> Self {
        Self {
            target: Vec3::ZERO,
            last_cull_pos: Vec3::splat(f32::MAX),
            last_cull_scale: -1.0,
            last_cull_dir: Vec3::ZERO,
            angle_2d: 0.0,
            orbit_offset_3d: Vec3::new(0.0, 180.0, 120.0),
        }
    }
}

/// Extracts up to two active touches without heap allocation.
#[inline]
fn two_active_touches(touches: &Touches) -> (usize, Option<&Touch>, Option<&Touch>) {
    let mut iter = touches.iter();
    let t1 = iter.next();
    let t2 = iter.next();
    let count = match (t1, t2) {
        (None, _) => 0,
        (Some(_), None) => 1,
        (Some(_), Some(_)) => 2 + iter.count(),
    };
    (count, t1, t2)
}

/// Basic orbital camera controller.
/// - Right Click and Drag to rotate.
/// - Mouse Wheel to zoom.
/// - Left Click and Drag to pan map only in Single Selection Mode.
pub fn camera_controller_system(
    time: Res<Time>,
    mut mouse_motion: MessageReader<MouseMotion>,
    mut mouse_wheel: MessageReader<MouseWheel>,
    mouse_button: Res<ButtonInput<MouseButton>>,
    keyboard: Res<ButtonInput<KeyCode>>,
    touches: Res<Touches>,
    mut query: Query<&mut Transform, With<Camera3d>>,
    mut state: ResMut<CameraState>,
    mode: Res<SelectionMode>,
) {
    let Ok(mut transform) = query.single_mut() else {
        return;
    };

    // Collect touch inputs without allocating a Vec.
    let mut touch_pan_delta = Vec2::ZERO;
    let mut touch_zoom_delta = 0.0;
    let mut touch_rotate_delta = 0.0;
    let mut touch_pitch_delta = 0.0;

    let (touch_count, t1_opt, t2_opt) = two_active_touches(&touches);
    if touch_count == 1 {
        if let Some(touch) = t1_opt {
            touch_pan_delta = touch.delta();
        }
    } else if touch_count == 2 {
        if let (Some(t1), Some(t2)) = (t1_opt, t2_opt) {
            let curr_dist = t1.position().distance(t2.position());
            let prev_dist = t1.previous_position().distance(t2.previous_position());
            touch_zoom_delta = curr_dist - prev_dist;

            let curr_angle = (t2.position() - t1.position()).to_angle();
            let prev_angle = (t2.previous_position() - t1.previous_position()).to_angle();

            let mut angle_diff = curr_angle - prev_angle;
            if angle_diff > std::f32::consts::PI {
                angle_diff -= std::f32::consts::TAU;
            } else if angle_diff < -std::f32::consts::PI {
                angle_diff += std::f32::consts::TAU;
            }
            touch_rotate_delta = angle_diff;

            let avg_curr_y = (t1.position().y + t2.position().y) * 0.5;
            let avg_prev_y = (t1.previous_position().y + t2.previous_position().y) * 0.5;
            touch_pitch_delta = avg_curr_y - avg_prev_y;
        }
    }

    // Keyboard Pan
    let mut move_dir = Vec3::ZERO;
    let forward = *transform.forward();
    let right = *transform.right();
    let pan_fwd = Vec3::new(forward.x, 0.0, forward.z).normalize_or_zero();
    let pan_side = Vec3::new(right.x, 0.0, right.z).normalize_or_zero();

    if keyboard.pressed(KeyCode::KeyW) || keyboard.pressed(KeyCode::ArrowUp) {
        move_dir += pan_fwd;
    }
    if keyboard.pressed(KeyCode::KeyS) || keyboard.pressed(KeyCode::ArrowDown) {
        move_dir -= pan_fwd;
    }
    if keyboard.pressed(KeyCode::KeyA) || keyboard.pressed(KeyCode::ArrowLeft) {
        move_dir -= pan_side;
    }
    if keyboard.pressed(KeyCode::KeyD) || keyboard.pressed(KeyCode::ArrowRight) {
        move_dir += pan_side;
    }

    if move_dir.length_squared() > 0.0 {
        let speed = 100.0;
        let delta = move_dir.normalize() * speed * time.delta_secs();
        transform.translation += delta;
        state.target += delta;
    }

    // Keyboard Rotation
    let mut rot_delta = 0.0;
    if keyboard.pressed(KeyCode::KeyQ) {
        rot_delta += 1.0;
    }
    if keyboard.pressed(KeyCode::KeyE) {
        rot_delta -= 1.0;
    }
    if rot_delta != 0.0 {
        let yaw = Quat::from_rotation_y(rot_delta * 1.5 * time.delta_secs());
        let focus = state.target;
        let mut offset = transform.translation - focus;
        offset = yaw * offset;
        transform.translation = focus + offset;
        transform.look_at(focus, Vec3::Y);
    }

    // Zoom (keyboard + mouse wheel + touch pinch), clamped relative to target.
    let mut zoom_amount = 0.0f32;
    if keyboard.pressed(KeyCode::KeyR) {
        zoom_amount += 50.0 * time.delta_secs();
    }
    if keyboard.pressed(KeyCode::KeyF) {
        zoom_amount -= 50.0 * time.delta_secs();
    }
    for event in mouse_wheel.read() {
        let sensitivity = match event.unit {
            MouseScrollUnit::Line => 5.0,
            MouseScrollUnit::Pixel => 0.15,
        };
        zoom_amount += event.y * sensitivity;
    }
    if touch_zoom_delta != 0.0 {
        zoom_amount += touch_zoom_delta * 0.2;
    }
    if zoom_amount != 0.0 {
        let offset = transform.translation - state.target;
        let dist = offset.length().max(MIN_CAMERA_3D_DIST);
        let dir = offset / dist;
        let new_dist = (dist - zoom_amount).clamp(MIN_CAMERA_3D_DIST, MAX_CAMERA_3D_DIST);
        transform.translation = state.target + dir * new_dist;
    }

    // Mouse motions
    let mut motion_delta = Vec2::ZERO;
    let mut has_motion = false;
    for event in mouse_motion.read() {
        motion_delta += event.delta;
        has_motion = true;
    }

    if has_motion {
        if *mode == SelectionMode::Single && mouse_button.pressed(MouseButton::Left) {
            let offset = transform.translation - state.target;
            let radius = offset.length();
            let factor = 0.002 * radius;
            let pan_delta = -pan_side * motion_delta.x * factor + pan_fwd * motion_delta.y * factor;
            transform.translation += pan_delta;
            state.target += pan_delta;
        } else if mouse_button.pressed(MouseButton::Right) {
            let yaw = Quat::from_rotation_y(-motion_delta.x * 0.005);
            let pitch = Quat::from_axis_angle(*transform.right(), -motion_delta.y * 0.005);
            orbit_around_target(&mut transform, state.target, yaw, pitch);
        }
    }

    // Touch pan & orbit
    if touch_pan_delta.length_squared() > 0.0 && *mode == SelectionMode::Single {
        let offset = transform.translation - state.target;
        let radius = offset.length();
        let factor = 0.002 * radius;
        let pan_delta =
            -pan_side * touch_pan_delta.x * factor + pan_fwd * touch_pan_delta.y * factor;
        transform.translation += pan_delta;
        state.target += pan_delta;
    }

    if touch_rotate_delta != 0.0 || touch_pitch_delta != 0.0 {
        let yaw = Quat::from_rotation_y(-touch_rotate_delta);
        let pitch = Quat::from_axis_angle(*transform.right(), -touch_pitch_delta * 0.005);
        orbit_around_target(&mut transform, state.target, yaw, pitch);
    }

    state.orbit_offset_3d = transform.translation - state.target;
}

fn orbit_around_target(transform: &mut Transform, focus: Vec3, yaw: Quat, pitch: Quat) {
    let offset = transform.translation - focus;
    let radius = offset.length().max(MIN_CAMERA_3D_DIST);
    let mut new_offset = yaw * pitch * offset;

    let min_y = (radius * 0.05).max(1.0);
    let max_y = radius * 0.98;
    if new_offset.y < min_y {
        new_offset.y = min_y;
        let xz_len = (radius * radius - min_y * min_y).max(0.0).sqrt();
        let current_xz_len = Vec2::new(new_offset.x, new_offset.z).length();
        if current_xz_len > 0.0 {
            new_offset.x = (new_offset.x / current_xz_len) * xz_len;
            new_offset.z = (new_offset.z / current_xz_len) * xz_len;
        }
    } else if new_offset.y > max_y {
        new_offset.y = max_y;
        let xz_len = (radius * radius - max_y * max_y).max(0.0).sqrt();
        let current_xz_len = Vec2::new(new_offset.x, new_offset.z).length();
        if current_xz_len > 0.0 {
            new_offset.x = (new_offset.x / current_xz_len) * xz_len;
            new_offset.z = (new_offset.z / current_xz_len) * xz_len;
        }
    }

    transform.translation = focus + new_offset;
    transform.look_at(focus, Vec3::Y);
}

pub fn camera_controller_2d_system(
    time: Res<Time>,
    mut mouse_wheel: MessageReader<MouseWheel>,
    mut mouse_motion: MessageReader<MouseMotion>,
    mouse_button: Res<ButtonInput<MouseButton>>,
    keyboard: Res<ButtonInput<KeyCode>>,
    touches: Res<Touches>,
    mut query: Query<&mut Transform, With<MapCamera2d>>,
    mut state: ResMut<CameraState>,
    mode: Res<SelectionMode>,
) {
    let Ok(mut transform) = query.single_mut() else {
        return;
    };

    let mut touch_pan_delta = Vec2::ZERO;
    let mut touch_zoom_delta = 0.0;
    let mut touch_rotate_delta = 0.0;

    let (touch_count, t1_opt, t2_opt) = two_active_touches(&touches);
    if touch_count == 1 {
        if let Some(touch) = t1_opt {
            touch_pan_delta = touch.delta();
        }
    } else if touch_count == 2 {
        if let (Some(t1), Some(t2)) = (t1_opt, t2_opt) {
            let curr_dist = t1.position().distance(t2.position());
            let prev_dist = t1.previous_position().distance(t2.previous_position());
            touch_zoom_delta = curr_dist - prev_dist;

            let curr_angle = (t2.position() - t1.position()).to_angle();
            let prev_angle = (t2.previous_position() - t1.previous_position()).to_angle();

            let mut angle_diff = curr_angle - prev_angle;
            if angle_diff > std::f32::consts::PI {
                angle_diff -= std::f32::consts::TAU;
            } else if angle_diff < -std::f32::consts::PI {
                angle_diff += std::f32::consts::TAU;
            }
            touch_rotate_delta = angle_diff;
        }
    }

    // Pan
    let mut move_dir = Vec2::ZERO;
    if keyboard.pressed(KeyCode::KeyW) || keyboard.pressed(KeyCode::ArrowUp) {
        move_dir.y += 1.0;
    }
    if keyboard.pressed(KeyCode::KeyS) || keyboard.pressed(KeyCode::ArrowDown) {
        move_dir.y -= 1.0;
    }
    if keyboard.pressed(KeyCode::KeyA) || keyboard.pressed(KeyCode::ArrowLeft) {
        move_dir.x -= 1.0;
    }
    if keyboard.pressed(KeyCode::KeyD) || keyboard.pressed(KeyCode::ArrowRight) {
        move_dir.x += 1.0;
    }

    let current_scale = transform.scale.x;
    if move_dir.length_squared() > 0.0 {
        let speed = 500.0 * current_scale;
        let dir = move_dir.normalize();
        let cos = state.angle_2d.cos();
        let sin = state.angle_2d.sin();
        let rx = dir.x * cos - dir.y * sin;
        let ry = dir.x * sin + dir.y * cos;
        let delta = Vec2::new(rx, ry) * speed * time.delta_secs();

        transform.translation.x += delta.x;
        transform.translation.y += delta.y;

        state.target.x = transform.translation.x;
        state.target.z = -transform.translation.y;
    }

    // Rotation Q/E
    let mut rot_delta = 0.0;
    if keyboard.pressed(KeyCode::KeyQ) {
        rot_delta += 1.0;
    }
    if keyboard.pressed(KeyCode::KeyE) {
        rot_delta -= 1.0;
    }
    if rot_delta != 0.0 {
        rotate_2d_camera(&mut transform, &mut state, rot_delta * CAMERA_2D_ROT_SPEED * time.delta_secs());
    }

    let mut motion_delta = Vec2::ZERO;
    let mut has_motion = false;
    for event in mouse_motion.read() {
        motion_delta += event.delta;
        has_motion = true;
    }

    if has_motion {
        if *mode == SelectionMode::Single && mouse_button.pressed(MouseButton::Left) {
            let cos = state.angle_2d.cos();
            let sin = state.angle_2d.sin();

            let drag_x = -motion_delta.x * current_scale;
            let drag_y = motion_delta.y * current_scale;

            let rx = drag_x * cos - drag_y * sin;
            let ry = drag_x * sin + drag_y * cos;

            transform.translation.x += rx;
            transform.translation.y += ry;

            state.target.x = transform.translation.x;
            state.target.z = -transform.translation.y;
        } else if mouse_button.pressed(MouseButton::Right) {
            rotate_2d_camera(&mut transform, &mut state, -motion_delta.x * 0.005);
        }
    }

    // Zoom
    let mut zoom_delta = 0.0;
    if keyboard.pressed(KeyCode::KeyR) {
        zoom_delta -= 1.0;
    }
    if keyboard.pressed(KeyCode::KeyF) {
        zoom_delta += 1.0;
    }

    for event in mouse_wheel.read() {
        let sensitivity = match event.unit {
            MouseScrollUnit::Line => 0.1 * CAMERA_2D_ZOOM_MULT,
            MouseScrollUnit::Pixel => 0.005 * CAMERA_2D_ZOOM_MULT,
        };
        zoom_delta -= event.y * sensitivity;
    }

    if zoom_delta != 0.0 {
        let new_scale =
            (transform.scale.x * (1.0 + zoom_delta * 5.0 * time.delta_secs())).clamp(0.01, 10.0);
        transform.scale = Vec3::new(new_scale, new_scale, 1.0);
    }

    if touch_pan_delta.length_squared() > 0.0 && *mode == SelectionMode::Single {
        let cos = state.angle_2d.cos();
        let sin = state.angle_2d.sin();

        let drag_x = -touch_pan_delta.x * transform.scale.x;
        let drag_y = touch_pan_delta.y * transform.scale.x;

        let rx = drag_x * cos - drag_y * sin;
        let ry = drag_x * sin + drag_y * cos;

        transform.translation.x += rx;
        transform.translation.y += ry;

        state.target.x = transform.translation.x;
        state.target.z = -transform.translation.y;
    }

    if touch_rotate_delta != 0.0 {
        rotate_2d_camera(&mut transform, &mut state, touch_rotate_delta);
    }

    if touch_zoom_delta != 0.0 {
        let new_scale = (transform.scale.x * (1.0 - touch_zoom_delta * 0.005)).clamp(0.01, 10.0);
        transform.scale = Vec3::new(new_scale, new_scale, 1.0);
    }
}

fn rotate_2d_camera(transform: &mut Transform, state: &mut CameraState, ang: f32) {
    state.angle_2d += ang;

    let cam_x = transform.translation.x;
    let cam_y = -transform.translation.y;
    let focus_x = state.target.x;
    let focus_y = state.target.z;

    let offset_x = cam_x - focus_x;
    let offset_y = cam_y - focus_y;
    let cos = ang.cos();
    let sin = ang.sin();
    let rx = offset_x * cos - offset_y * sin;
    let ry = offset_x * sin + offset_y * cos;

    transform.translation.x = focus_x + rx;
    transform.translation.y = -(focus_y + ry);
    transform.rotation = Quat::from_rotation_z(state.angle_2d);
}
