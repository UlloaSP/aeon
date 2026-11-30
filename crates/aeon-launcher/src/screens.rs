//! Swapping what the screens show: where each window goes. The Win32 side,
//! which finds the screens and windows and moves them, is `sys::swap_screens`.

/// A rectangle in screen pixels; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    pub fn width(&self) -> i32 {
        self.right - self.left
    }

    pub fn height(&self) -> i32 {
        self.bottom - self.top
    }
}

/// Where `window` goes when what screen area `from` shows moves to `to`: the
/// same place and size relative to each, so a window on the left half of one
/// screen takes the left half of the other, whatever their resolutions.
/// Each edge is mapped on its own, so windows side by side stay side by side.
pub fn map(window: Rect, from: Rect, to: Rect) -> Rect {
    let scale = |v: i32, from_start: i32, from_len: i32, to_start: i32, to_len: i32| {
        if from_len <= 0 {
            return to_start + (v - from_start);
        }
        let offset = i64::from(v - from_start) * i64::from(to_len) / i64::from(from_len);
        to_start + offset as i32
    };
    let x = |v| scale(v, from.left, from.width(), to.left, to.width());
    let y = |v| scale(v, from.top, from.height(), to.top, to.height());
    Rect {
        left: x(window.left),
        top: y(window.top),
        right: x(window.right),
        bottom: y(window.bottom),
    }
}

/// The screen whose windows screen `i` takes, with screens ordered left to
/// right: the next one, so two swap and more turn round.
pub fn next(screens: usize, i: usize) -> usize {
    (i + 1) % screens.max(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> Rect {
        Rect {
            left,
            top,
            right,
            bottom,
        }
    }

    #[test]
    fn a_window_keeps_its_place_on_a_screen_of_the_same_size() {
        let left = rect(0, 0, 1920, 1040);
        let right = rect(1920, 0, 3840, 1040);
        let window = rect(100, 50, 900, 650);
        assert_eq!(map(window, left, right), rect(2020, 50, 2820, 650));
        assert_eq!(map(map(window, left, right), right, left), window);
    }

    #[test]
    fn a_window_keeps_its_share_of_a_screen_of_another_size() {
        // A 4K screen on the left, a 1080p one above its right edge.
        let big = rect(0, 0, 3840, 2100);
        let small = rect(3840, -500, 5760, 540);
        let half = rect(0, 0, 1920, 2100);
        assert_eq!(map(half, big, small), rect(3840, -500, 4800, 540));
    }

    #[test]
    fn two_screens_swap_and_three_turn_round() {
        assert_eq!((next(2, 0), next(2, 1)), (1, 0));
        assert_eq!((next(3, 0), next(3, 1), next(3, 2)), (1, 2, 0));
    }
}
