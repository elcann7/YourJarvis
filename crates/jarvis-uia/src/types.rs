use serde::{Deserialize, Serialize};

/// Axis-aligned screen-space bounding rectangle in physical pixels.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl UiRect {
    /// Width of the rectangle in pixels (clamped to >= 0).
    #[inline]
    pub fn width(&self) -> i32 {
        (self.right - self.left).max(0)
    }

    /// Height of the rectangle in pixels (clamped to >= 0).
    #[inline]
    pub fn height(&self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    /// Center point `(x, y)` of the rectangle in screen coordinates.
    #[inline]
    pub fn center(&self) -> (i32, i32) {
        (
            self.left + (self.right - self.left) / 2,
            self.top + (self.bottom - self.top) / 2,
        )
    }

    /// Returns `true` if the rectangle has positive width and height.
    #[inline]
    pub fn is_valid(&self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

/// Compact representation of an accessible UI element extracted via Windows UI Automation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiElement {
    pub id: String,
    pub name: String,
    pub role: String,
    pub automation_id: String,
    pub rect: UiRect,
    pub is_enabled: bool,
    pub is_password: bool,
    pub has_focus: bool,
}

/// Visible browser tab discovered via UIA `TabItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTab {
    pub title: String,
    pub rect: UiRect,
    pub is_selected: bool,
}

/// Snapshot of the active foreground window's accessible UI tree.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSnapshot {
    pub hwnd: isize,
    pub window_title: String,
    pub process_name: String,
    pub elements: Vec<UiElement>,
    #[serde(default)]
    pub tabs: Vec<BrowserTab>,
    pub password_rects: Vec<UiRect>,
    pub capture_ms: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_rect_geometry_helpers() {
        let r = UiRect {
            left: 100,
            top: 200,
            right: 300,
            bottom: 260,
        };
        assert!(r.is_valid());
        assert_eq!(r.width(), 200);
        assert_eq!(r.height(), 60);
        assert_eq!(r.center(), (200, 230));

        let neg = UiRect {
            left: -500,
            top: -100,
            right: -100,
            bottom: 100,
        };
        assert!(neg.is_valid());
        assert_eq!(neg.width(), 400);
        assert_eq!(neg.height(), 200);
        assert_eq!(neg.center(), (-300, 0));

        let empty = UiRect {
            left: 50,
            top: 50,
            right: 50,
            bottom: 80,
        };
        assert!(!empty.is_valid());
        assert_eq!(empty.width(), 0);

        let inverted = UiRect {
            left: 100,
            top: 100,
            right: 40,
            bottom: 20,
        };
        assert!(!inverted.is_valid());
        assert_eq!(inverted.width(), 0);
        assert_eq!(inverted.height(), 0);
    }
}
