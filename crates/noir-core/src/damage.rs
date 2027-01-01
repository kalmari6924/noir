//! Overflow-safe multi-rect damage coalescing and per-swapchain-slot damage ring.
//! Replaces `EGL_EXT_buffer_age` in Vulkan incremental rendering so idle frames
//! burn zero fragments and skip acquire/present completely.

pub const MAX_DAMAGE_RECTS: usize = 16;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Extent2D {
    pub width: u32,
    pub height: u32,
}

impl Extent2D {
    pub const fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DamageRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DamageRect {
    pub const EMPTY: Self = Self {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    };

    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub const fn full(extent: Extent2D) -> Self {
        Self {
            x: 0,
            y: 0,
            width: extent.width,
            height: extent.height,
        }
    }

    pub fn from_f32_bounds(x0: f32, y0: f32, x1: f32, y1: f32, pad: f32, bounds: Extent2D) -> Self {
        let min_x = (x0 - pad).floor().max(0.0) as u32;
        let min_y = (y0 - pad).floor().max(0.0) as u32;
        let max_x = (x1 + pad).ceil().max(0.0) as u32;
        let max_y = (y1 + pad).ceil().max(0.0) as u32;
        Self::new(
            min_x,
            min_y,
            max_x.saturating_sub(min_x),
            max_y.saturating_sub(min_y),
        )
        .clamp(bounds)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    #[inline]
    pub const fn area(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    #[inline]
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    #[inline]
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    pub fn clamp(self, extent: Extent2D) -> Self {
        let x0 = self.x.min(extent.width);
        let y0 = self.y.min(extent.height);
        let x1 = self.right().min(extent.width);
        let y1 = self.bottom().min(extent.height);
        Self {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }

    pub fn overlaps_or_touches(self, other: Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.x <= other.right()
            && other.x <= self.right()
            && self.y <= other.bottom()
            && other.y <= self.bottom()
    }

    pub fn contains(self, other: Self) -> bool {
        if other.is_empty() {
            return true;
        }
        self.x <= other.x
            && self.y <= other.y
            && self.right() >= other.right()
            && self.bottom() >= other.bottom()
    }

    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x0 = self.x.min(other.x);
        let y0 = self.y.min(other.y);
        let x1 = self.right().max(other.right());
        let y1 = self.bottom().max(other.bottom());
        Self {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }

    pub fn align_outward(self, granularity: Extent2D, bounds: Extent2D) -> Self {
        if self.is_empty() {
            return self;
        }
        let gx = granularity.width.max(1);
        let gy = granularity.height.max(1);
        let x0 = (self.x / gx) * gx;
        let y0 = (self.y / gy) * gy;
        let x1 = self.right().next_multiple_of(gx).min(bounds.width);
        let y1 = self.bottom().next_multiple_of(gy).min(bounds.height);
        Self {
            x: x0,
            y: y0,
            width: x1 - x0,
            height: y1 - y0,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DamageRegion {
    rects: Vec<DamageRect>,
}

impl DamageRegion {
    pub fn empty() -> Self {
        Self { rects: Vec::new() }
    }

    pub fn full(extent: Extent2D) -> Self {
        let mut region = Self::empty();
        let rect = DamageRect::full(extent);
        if !rect.is_empty() {
            region.rects.push(rect);
        }
        region
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }

    #[inline]
    pub fn rects(&self) -> &[DamageRect] {
        &self.rects
    }

    pub fn clear(&mut self) {
        self.rects.clear();
    }

    pub fn total_area(&self) -> u64 {
        self.rects.iter().map(|r| r.area()).sum()
    }

    pub fn bounding_box(&self) -> Option<DamageRect> {
        let mut iter = self.rects.iter().copied();
        let first = iter.next()?;
        Some(iter.fold(first, DamageRect::union))
    }

    pub fn push(&mut self, rect: DamageRect, bounds: Extent2D) {
        let mut candidate = rect.clamp(bounds);
        if candidate.is_empty() {
            return;
        }

        loop {
            let mut merged_any = false;
            let mut i = 0;
            while i < self.rects.len() {
                if self.rects[i].contains(candidate) {
                    return;
                }
                if candidate.overlaps_or_touches(self.rects[i]) {
                    let removed = self.rects.swap_remove(i);
                    candidate = candidate.union(removed);
                    merged_any = true;
                } else {
                    i += 1;
                }
            }
            if !merged_any {
                break;
            }
        }

        self.rects.push(candidate);

        while self.rects.len() > MAX_DAMAGE_RECTS {
            let mut best_pair = (0, 1);
            let mut best_waste = u64::MAX;
            for i in 0..self.rects.len() {
                for j in (i + 1)..self.rects.len() {
                    let a = self.rects[i];
                    let b = self.rects[j];
                    let u = a.union(b);
                    let waste = u.area().saturating_sub(a.area().max(b.area()));
                    if waste < best_waste {
                        best_waste = waste;
                        best_pair = (i, j);
                    }
                }
            }
            let (i, j) = best_pair;
            let b = self.rects.swap_remove(j);
            self.rects[i] = self.rects[i].union(b);
        }
    }

    pub fn merge_from(&mut self, other: &Self, bounds: Extent2D) {
        for &rect in &other.rects {
            self.push(rect, bounds);
        }
    }

    pub fn aligned(&self, granularity: Extent2D, bounds: Extent2D) -> Self {
        let mut out = Self::empty();
        for &rect in &self.rects {
            out.push(rect.align_outward(granularity, bounds), bounds);
        }
        out
    }

    /// If dirty area exceeds `fraction` of the full surface, collapse to a single full rect.
    pub fn simplify_for_surface(self, bounds: Extent2D, max_fraction: f64) -> Self {
        let total = bounds.width as u64 * bounds.height as u64;
        if total > 0 && (self.total_area() as f64 / total as f64) > max_fraction {
            Self::full(bounds)
        } else {
            self
        }
    }
}

pub struct SwapchainDamageRing {
    slots: Vec<DamageRegion>,
    extent: Extent2D,
}

impl SwapchainDamageRing {
    pub fn new(image_count: usize, extent: Extent2D) -> Self {
        Self {
            slots: (0..image_count)
                .map(|_| DamageRegion::full(extent))
                .collect(),
            extent,
        }
    }

    pub fn reset(&mut self, image_count: usize, extent: Extent2D) {
        self.extent = extent;
        self.slots = (0..image_count)
            .map(|_| DamageRegion::full(extent))
            .collect();
    }

    pub fn push_scene_damage(&mut self, region: &DamageRegion) {
        if region.is_empty() {
            return;
        }
        for slot in &mut self.slots {
            slot.merge_from(region, self.extent);
        }
    }

    pub fn push_rect(&mut self, rect: DamageRect) {
        if rect.is_empty() {
            return;
        }
        for slot in &mut self.slots {
            slot.push(rect, self.extent);
        }
    }

    pub fn any_slot_dirty(&self) -> bool {
        self.slots.iter().any(|slot| !slot.is_empty())
    }

    pub fn take_for_image(&mut self, image_index: usize) -> DamageRegion {
        self.slots
            .get_mut(image_index)
            .map(std::mem::take)
            .unwrap_or_else(DamageRegion::empty)
    }

    pub fn invalidate_all(&mut self) {
        for slot in &mut self.slots {
            *slot = DamageRegion::full(self.extent);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_overlapping_and_keeps_disjoint_rects() {
        let bounds = Extent2D::new(1920, 1080);
        let mut r = DamageRegion::empty();
        r.push(DamageRect::new(10, 10, 100, 100), bounds);
        r.push(DamageRect::new(50, 50, 100, 100), bounds);
        r.push(DamageRect::new(1400, 800, 80, 60), bounds);
        assert_eq!(r.rects().len(), 2);
        assert_eq!(r.rects()[0], DamageRect::new(10, 10, 140, 140));
    }
}
