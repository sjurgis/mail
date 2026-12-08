//! The reader's text size, chosen with Zoom In and Zoom Out (Cmd + and
//! Cmd −). It applies to every message and is saved with the settings, while
//! a pinch zooms only the message on screen.
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, Ordering};

pub(crate) const MIN: f32 = 0.5;
pub(crate) const MAX: f32 = 3.0;

static ZOOM: AtomicU32 = AtomicU32::new(0x3f80_0000); // 1.0

thread_local! {
    static SAVE: RefCell<Option<Box<dyn Fn(u32)>>> = const { RefCell::new(None) };
}

fn percent(zoom: f32) -> u32 {
    (zoom.clamp(MIN, MAX) * 100.0).round() as u32
}

/// The chosen size, 1.0 for the messages' own.
pub(crate) fn get() -> f32 {
    f32::from_bits(ZOOM.load(Ordering::Relaxed))
}

/// Applies a saved size, in percent, without saving it again.
pub(crate) fn load(saved_percent: u32) {
    let zoom = (saved_percent as f32 / 100.0).clamp(MIN, MAX);
    ZOOM.store(zoom.to_bits(), Ordering::Relaxed);
}

/// Chooses a new size, rounded to whole percent, and saves it.
pub(crate) fn change(zoom: f32) -> f32 {
    let saved = percent(zoom);
    load(saved);
    SAVE.with(|save| {
        if let Some(save) = save.borrow().as_ref() {
            save(saved);
        }
    });
    get()
}

/// How a chosen size is saved, set once the settings can be written.
pub(crate) fn set_saver(save: impl Fn(u32) + 'static) {
    SAVE.with(|slot| *slot.borrow_mut() = Some(Box::new(save)));
}

#[cfg(test)]
mod tests {
    // The size itself is process-wide, which other tests' renderers read,
    // so only the rounding is checked here.
    #[test]
    fn sizes_round_to_percent_and_stay_in_range() {
        assert_eq!(super::percent(1.2 * 1.2), 144);
        assert_eq!(super::percent(10.0), 300);
        assert_eq!(super::percent(0.1), 50);
    }
}
