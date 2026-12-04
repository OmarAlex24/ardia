//! Shrinks a hidden window's drawables so their memory goes back to the system.
//!
//! A `CAMetalLayer` keeps a pool of full-window drawables. Changing its
//! `drawableSize` releases the pooled drawables of the old size, while the one
//! on screen stays the layer's contents until the next frame replaces it. So a
//! hidden window parks at a tiny drawable size and keeps showing its last frame,
//! and it gets its full size back before drawing again.

use super::renderer::{self, Renderer};
use gpui::{DevicePixels, Size, size};

pub(super) const PARKED_DRAWABLE_SIZE: Size<DevicePixels> = size(DevicePixels(1), DevicePixels(1));

const PARK_DRAWABLES_ENV: &str = "ARDIA_GPUI_PARK_DRAWABLES";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ParkReason {
    Occlusion,
    Idle,
}

#[derive(Debug)]
pub(super) struct DrawableParking {
    enabled: bool,
    parked: Option<(Size<DevicePixels>, ParkReason)>,
    pool_user: Option<renderer::InstanceBufferPoolUser>,
}

impl Default for DrawableParking {
    fn default() -> Self {
        Self {
            enabled: true,
            parked: None,
            pool_user: None,
        }
    }
}

impl DrawableParking {
    pub(super) fn from_env() -> Self {
        Self {
            enabled: std::env::var(PARK_DRAWABLES_ENV).map_or(true, |value| value != "0"),
            parked: None,
            pool_user: None,
        }
    }

    pub(super) fn sharing(mut self, instance_buffer_pool: &renderer::Context) -> Self {
        self.pool_user = Some(renderer::InstanceBufferPool::register_user(
            instance_buffer_pool,
        ));
        self
    }

    fn release_pool(&self, instance_buffer_pool: &renderer::Context) {
        if let Some(user) = &self.pool_user {
            user.set_idle(true);
        }
        instance_buffer_pool.lock().shrink_if_every_user_idle();
    }

    pub(super) fn is_parked(&self) -> bool {
        self.parked.is_some()
    }

    pub(super) fn is_occlusion_parked(&self) -> bool {
        matches!(self.parked, Some((_, ParkReason::Occlusion)))
    }

    pub(super) fn is_idle_parked(&self) -> bool {
        matches!(self.parked, Some((_, ParkReason::Idle)))
    }

    pub(super) fn park(&mut self, current: Size<DevicePixels>) -> Option<Size<DevicePixels>> {
        if !self.enabled {
            return None;
        }
        if let Some((_, reason)) = &mut self.parked {
            *reason = ParkReason::Occlusion;
            return None;
        }
        if area(current) <= area(PARKED_DRAWABLE_SIZE) {
            return None;
        }
        self.parked = Some((current, ParkReason::Occlusion));
        Some(PARKED_DRAWABLE_SIZE)
    }

    pub(super) fn park_idle(&mut self, current: Size<DevicePixels>) -> Option<Size<DevicePixels>> {
        if !self.enabled || self.is_parked() || area(current) <= area(PARKED_DRAWABLE_SIZE) {
            return None;
        }
        self.parked = Some((current, ParkReason::Idle));
        Some(PARKED_DRAWABLE_SIZE)
    }

    pub(super) fn unpark(&mut self) -> Option<Size<DevicePixels>> {
        self.parked.take().map(|(full_size, _)| full_size)
    }

    pub(super) fn resize(&mut self, new_size: Size<DevicePixels>) -> Option<Size<DevicePixels>> {
        match &mut self.parked {
            Some((full_size, _)) => {
                *full_size = new_size;
                None
            }
            None => Some(new_size),
        }
    }
}

pub(super) fn park_layer(
    parking: &mut DrawableParking,
    renderer: &mut Renderer,
    instance_buffer_pool: &renderer::Context,
) -> bool {
    let Some(layer) = renderer.layer() else {
        return false;
    };
    let current = layer.drawableSize();
    let current = size(
        DevicePixels(current.width.round() as i32),
        DevicePixels(current.height.round() as i32),
    );
    if let Some(parked_size) = parking.park(current) {
        renderer.update_drawable_size(parked_size);
        renderer.release_intermediate_textures();
        parking.release_pool(instance_buffer_pool);
        return true;
    }
    false
}

pub(super) fn park_layer_idle(
    parking: &mut DrawableParking,
    renderer: &mut Renderer,
    instance_buffer_pool: &renderer::Context,
) -> bool {
    let Some(layer) = renderer.layer() else {
        return false;
    };
    let current = layer.drawableSize();
    let current = size(
        DevicePixels(current.width.round() as i32),
        DevicePixels(current.height.round() as i32),
    );
    if let Some(parked_size) = parking.park_idle(current) {
        renderer.update_drawable_size(parked_size);
        renderer.release_intermediate_textures();
        parking.release_pool(instance_buffer_pool);
        return true;
    }
    false
}

pub(super) fn unpark_layer(parking: &mut DrawableParking, renderer: &mut Renderer) -> bool {
    match parking.unpark() {
        Some(full_size) => {
            if let Some(user) = &parking.pool_user {
                user.set_idle(false);
            }
            renderer.update_drawable_size(full_size);
            true
        }
        None => false,
    }
}

fn area(size: Size<DevicePixels>) -> i64 {
    i64::from(size.width.0.max(0)) * i64::from(size.height.0.max(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device_size(width: i32, height: i32) -> Size<DevicePixels> {
        size(DevicePixels(width), DevicePixels(height))
    }

    #[test]
    fn parking_shrinks_the_drawables_and_unparking_restores_them() {
        let mut parking = DrawableParking::default();
        assert_eq!(
            parking.park(device_size(2400, 1520)),
            Some(PARKED_DRAWABLE_SIZE)
        );
        assert!(parking.is_parked());
        assert_eq!(parking.park(PARKED_DRAWABLE_SIZE), None, "already parked");
        assert_eq!(parking.unpark(), Some(device_size(2400, 1520)));
        assert!(!parking.is_parked());
        assert_eq!(parking.unpark(), None, "nothing left to restore");
    }

    #[test]
    fn disabled_parking_leaves_the_drawables_alone() {
        let mut parking = DrawableParking {
            enabled: false,
            parked: None,
            pool_user: None,
        };
        assert_eq!(parking.park(device_size(2400, 1520)), None);
        assert_eq!(parking.park_idle(device_size(2400, 1520)), None);
        assert!(!parking.is_parked());
    }

    #[test]
    fn idle_parking_upgrades_to_occlusion_and_unparks_to_full_size() {
        let mut parking = DrawableParking::default();
        assert_eq!(
            parking.park_idle(device_size(2880, 1730)),
            Some(PARKED_DRAWABLE_SIZE)
        );
        assert!(parking.is_idle_parked());
        assert!(!parking.is_occlusion_parked());
        assert_eq!(parking.park(PARKED_DRAWABLE_SIZE), None);
        assert!(parking.is_occlusion_parked());
        assert!(!parking.is_idle_parked());
        assert_eq!(parking.unpark(), Some(device_size(2880, 1730)));
        assert!(!parking.is_parked());
    }

    #[test]
    fn a_layer_without_drawables_is_not_parked() {
        let mut parking = DrawableParking::default();
        assert_eq!(parking.park(device_size(0, 0)), None);
        assert_eq!(parking.park(PARKED_DRAWABLE_SIZE), None);
        assert!(!parking.is_parked());
    }

    fn layer_size(renderer: &Renderer) -> Size<DevicePixels> {
        let size = renderer.layer().unwrap().drawableSize();
        device_size(size.width as i32, size.height as i32)
    }

    #[test]
    fn a_parked_layer_draws_at_its_full_size_once_unparked() {
        let pool = renderer::Context::default();
        let mut renderer = renderer::new_renderer(pool.clone(), false, false, false).unwrap();
        renderer.update_drawable_size(device_size(640, 400));
        let mut parking = DrawableParking::default();

        park_layer(&mut parking, &mut renderer, &pool);
        assert_eq!(layer_size(&renderer), PARKED_DRAWABLE_SIZE);
        park_layer(&mut parking, &mut renderer, &pool);
        assert!(parking.is_parked(), "parking twice keeps the full size");

        assert!(unpark_layer(&mut parking, &mut renderer));
        assert_eq!(layer_size(&renderer), device_size(640, 400));
        let drawable = renderer.layer().unwrap().nextDrawable().unwrap();
        let texture = objc2_quartz_core::CAMetalDrawable::texture(&*drawable);
        assert_eq!(
            (
                objc2_metal::MTLTexture::width(&*texture),
                objc2_metal::MTLTexture::height(&*texture)
            ),
            (640, 400),
            "the first frame after unparking gets a full-size drawable"
        );
        assert!(!unpark_layer(&mut parking, &mut renderer));
    }

    #[test]
    fn a_resize_while_parked_is_applied_on_unpark() {
        let mut parking = DrawableParking::default();
        parking.park(device_size(2400, 1520));
        assert_eq!(parking.resize(device_size(1800, 1200)), None);
        assert_eq!(parking.unpark(), Some(device_size(1800, 1200)));
        assert_eq!(
            parking.resize(device_size(1000, 800)),
            Some(device_size(1000, 800)),
            "an unparked layer resizes at once"
        );
    }

    #[test]
    fn one_window_parking_leaves_the_shared_pool_to_a_window_still_drawing() {
        let pool = renderer::Context::default();
        let mut windows = (0..3)
            .map(|_| {
                let mut renderer =
                    renderer::new_renderer(pool.clone(), false, false, false).unwrap();
                renderer.update_drawable_size(device_size(640, 400));
                (DrawableParking::default().sharing(&pool), renderer)
            })
            .collect::<Vec<_>>();
        let (first, rest) = windows.split_first_mut().unwrap();
        let (second, rest) = rest.split_first_mut().unwrap();
        let animating = &mut rest[0];

        park_layer_idle(&mut first.0, &mut first.1, &pool);
        assert!(!pool.lock().every_user_idle());
        park_layer(&mut second.0, &mut second.1, &pool);
        assert!(
            !pool.lock().every_user_idle(),
            "the animating window still draws from the pool"
        );

        park_layer_idle(&mut animating.0, &mut animating.1, &pool);
        assert!(pool.lock().every_user_idle());
        assert!(unpark_layer(&mut first.0, &mut first.1));
        assert!(!pool.lock().every_user_idle());
        drop(windows);
        assert!(pool.lock().every_user_idle());
    }
}
