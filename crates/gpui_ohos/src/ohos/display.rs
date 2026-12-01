use std::fmt::Debug;

use uuid::Uuid;

use crate::{Bounds, DisplayId, Pixels, PlatformDisplay, Result, point, px, size};

/// 这台 2in1 的面板尺寸，设备像素。系统的默认显示器报的是竖屏 1260x2719，所以显示器的
/// 边界按 XComponent surface 的尺寸算，拿不到 surface 时用这个值。
pub(crate) const DEFAULT_PANEL: (u32, u32) = (3120, 2080);

/// The OHOS display, whose bounds follow the XComponent surface size.
#[derive(Clone)]
pub(crate) struct OhosDisplay {
    id: DisplayId,
    bounds: Bounds<Pixels>,
}

impl OhosDisplay {
    pub(crate) fn new(width_px: u32, height_px: u32, scale: f32) -> Self {
        let scale = if scale > 0.0 { scale } else { 1.0 };
        let bounds = if width_px > 0 && height_px > 0 {
            Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(width_px as f32 / scale), px(height_px as f32 / scale)),
            )
        } else {
            Bounds::new(
                point(px(0.0), px(0.0)),
                size(px(DEFAULT_PANEL.0 as f32), px(DEFAULT_PANEL.1 as f32)),
            )
        };
        Self {
            id: DisplayId::new(0),
            bounds,
        }
    }
}

impl Debug for OhosDisplay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OhosDisplay")
            .field("id", &self.id)
            .field("bounds", &self.bounds)
            .finish()
    }
}

impl PlatformDisplay for OhosDisplay {
    fn id(&self) -> DisplayId {
        self.id
    }

    fn uuid(&self) -> Result<Uuid> {
        Ok(Uuid::from_bytes([
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x01,
        ]))
    }

    fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    fn visible_bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    /// The panel refreshes at 120 Hz; the backend takes every frame the host offers,
    /// so reporting it here lets gpui reason about animation step size.
    fn refresh_interval(&self) -> Option<std::time::Duration> {
        Some(std::time::Duration::from_nanos(8_333_333))
    }
}
