//! Dynamic PageFS page-cache budget policy.
//!
//! Replaces the hard-coded `512` / `64` page cap in `os/src/fs/pagefs.rs` with a pure policy
//! computed from live Buddy frame pressure. This module is standalone so Wave 2b can call it
//! from PageFS without modifying the filesystem in Wave 2a.
//!
//! Semantics:
//! - `free <= low_watermark_frames` is [`CachePressure::Critical`] and yields a budget of `0`
//!   pages: the cache must bypass insertion/evict existing pages instead of competing with
//!   faults for the reserved emergency frames.
//! - Otherwise `usable = clamp(free, total) - low_watermark`, and the budget is
//!   `usable / divisor`, clamped to `[min_pages, upper]` where `upper = min(max_pages, total)`
//!   and `min_pages` only applies when at least that many usable frames exist. The result never
//!   exceeds `usable` or `total`.
//! - `divisor == 0` is treated as `1` (never divides by zero); `max_pages == 0` or
//!   `total_frames == 0` yields `0`.

#![allow(dead_code)]

/// Default PageFS cache budget parameters (pages are 4 KiB).
pub const DEFAULT_PAGEFS_CACHE_MIN_PAGES: usize = 16;
pub const DEFAULT_PAGEFS_CACHE_MAX_PAGES: usize = 1024;
pub const DEFAULT_PAGEFS_CACHE_DIVISOR: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheBudgetParams {
    pub min_pages: usize,
    pub max_pages: usize,
    pub divisor: usize,
}

impl CacheBudgetParams {
    pub const fn new(min_pages: usize, max_pages: usize, divisor: usize) -> Self {
        Self {
            min_pages,
            max_pages,
            divisor,
        }
    }

    /// Drop-in defaults for PageFS: floor 16 pages, cap 1024 pages (4 MiB), scale 1/64 of
    /// usable frames above the low watermark.
    pub const fn pagefs_default() -> Self {
        Self {
            min_pages: DEFAULT_PAGEFS_CACHE_MIN_PAGES,
            max_pages: DEFAULT_PAGEFS_CACHE_MAX_PAGES,
            divisor: DEFAULT_PAGEFS_CACHE_DIVISOR,
        }
    }
}

impl Default for CacheBudgetParams {
    fn default() -> Self {
        Self::pagefs_default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachePressure {
    /// More than 1/8 of total frames remains above the low watermark.
    Normal,
    /// Free frames are above the watermark but the margin is thin.
    Low,
    /// Free frames are at or below the reserved low watermark (budget is zero).
    Critical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CacheBudgetDecision {
    pub pages: usize,
    pub pressure: CachePressure,
}

/// Classify memory pressure for cache decisions.
pub fn cache_pressure(
    total_frames: usize,
    free_frames: usize,
    low_watermark_frames: usize,
) -> CachePressure {
    if total_frames == 0 {
        return CachePressure::Critical;
    }
    let free = free_frames.min(total_frames);
    if free <= low_watermark_frames {
        return CachePressure::Critical;
    }
    let usable = free - low_watermark_frames;
    let low_band = (total_frames / 8).max(1);
    if usable < low_band {
        CachePressure::Low
    } else {
        CachePressure::Normal
    }
}

/// Pure dynamic page-cache budget in 4 KiB pages.
pub fn cache_budget_pages(
    total_frames: usize,
    free_frames: usize,
    low_watermark_frames: usize,
    params: CacheBudgetParams,
) -> usize {
    if total_frames == 0 || params.max_pages == 0 {
        return 0;
    }
    let free = free_frames.min(total_frames);
    if free <= low_watermark_frames {
        return 0;
    }
    let usable = free - low_watermark_frames;
    let divisor = if params.divisor == 0 {
        1
    } else {
        params.divisor
    };
    let raw = usable / divisor;
    let upper = params.max_pages.min(total_frames).min(usable);
    if upper == 0 {
        return 0;
    }
    let min_eff = params.min_pages.min(upper);
    let budget = if params.min_pages <= usable && usable >= min_eff {
        raw.max(min_eff)
    } else {
        raw
    };
    budget.min(upper).min(usable)
}

/// Budget plus pressure classification, the recommended PageFS call shape.
pub fn cache_budget_decision(
    total_frames: usize,
    free_frames: usize,
    low_watermark_frames: usize,
    params: CacheBudgetParams,
) -> CacheBudgetDecision {
    CacheBudgetDecision {
        pages: cache_budget_pages(total_frames, free_frames, low_watermark_frames, params),
        pressure: cache_pressure(total_frames, free_frames, low_watermark_frames),
    }
}

/// Convenience helper using [`CacheBudgetParams::pagefs_default`].
pub fn pagefs_cache_budget(
    total_frames: usize,
    free_frames: usize,
    low_watermark_frames: usize,
) -> CacheBudgetDecision {
    cache_budget_decision(
        total_frames,
        free_frames,
        low_watermark_frames,
        CacheBudgetParams::pagefs_default(),
    )
}
