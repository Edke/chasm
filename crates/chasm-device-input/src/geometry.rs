//! Points and rectangles on a device's screen, and how they map to its panel.
//!
//! Everything public is in *interface points*: the coordinates apps lay out
//! in, with the origin at the top left of the interface as it is shown. The
//! panel's digitizer is fixed to the hardware, so a rotated interface needs
//! [`Screen::to_panel`] in between.

/// A position in interface points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }

    /// The point `fraction` of the way from here to `end`.
    pub fn toward(self, end: Point, fraction: f64) -> Point {
        Point::new(
            self.x + (end.x - self.x) * fraction,
            self.y + (end.y - self.y) * fraction,
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Size {
    pub width: f64,
    pub height: f64,
}

/// A rectangle in interface points.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn center(&self) -> Point {
        Point::new(self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// The part both cover, or `None` if that has no area.
    pub fn intersection(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let width = (self.x + self.width).min(other.x + other.width) - x;
        let height = (self.y + self.height).min(other.y + other.height) - y;
        (width > 0.0 && height > 0.0).then(|| Rect::new(x, y, width, height))
    }

    /// The largest rectangle that `cover` leaves of it: all of it, or what is
    /// on one side, if that is more than an edge.
    pub fn without(&self, cover: &Rect) -> Option<Rect> {
        const EDGE: f64 = 12.0;
        let Some(both) = self.intersection(cover) else {
            return Some(*self);
        };
        let (right, bottom) = (self.x + self.width, self.y + self.height);
        let (after, below) = (both.x + both.width, both.y + both.height);
        [
            Rect::new(self.x, self.y, self.width, both.y - self.y),
            Rect::new(self.x, below, self.width, bottom - below),
            Rect::new(self.x, self.y, both.x - self.x, self.height),
            Rect::new(after, self.y, right - after, self.height),
        ]
        .into_iter()
        .filter(|r| r.width >= EDGE && r.height >= EDGE)
        .max_by(|a, b| (a.width * a.height).total_cmp(&(b.width * b.height)))
    }

    pub fn contains(&self, point: Point) -> bool {
        (self.x..self.x + self.width).contains(&point.x)
            && (self.y..self.y + self.height).contains(&point.y)
    }

    /// The smallest rectangle that holds both.
    pub fn union(&self, other: &Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        Rect::new(x, y, right - x, bottom - y)
    }

    /// Whether every side is within `tolerance` points of `other`'s.
    pub fn is_near(&self, other: &Rect, tolerance: f64) -> bool {
        (self.x - other.x).abs() <= tolerance
            && (self.y - other.y).abs() <= tolerance
            && (self.width - other.width).abs() <= tolerance
            && (self.height - other.height).abs() <= tolerance
    }
}

/// How the interface is turned on the panel, seen with the panel upright. A
/// device held turned to the left has it turned clockwise.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Rotation {
    #[default]
    Upright,
    Clockwise,
    UpsideDown,
    Counterclockwise,
}

/// The screen edge a touch comes in from. System edge gestures, such as going
/// home, are recognised by this mark on the touch and not by its position.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Edge {
    Top,
    Right,
    Bottom,
    Left,
}

/// A position on the panel as fractions of its width and height, whatever the
/// interface's rotation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PanelPoint {
    pub x: f64,
    pub y: f64,
}

/// Whether a folding device is closed (outer screen) or open (inner screen).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fold {
    Closed,
    Open,
}

/// The screen that is in use, as the device last described it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    /// The unrotated panel, in points.
    pub panel: Size,
    /// Pixels per point.
    pub scale: f64,
    pub rotation: Rotation,
    /// Which digitizer reaches this screen, on a device with more than one
    /// screen; 0 is the device's only one.
    pub digitizer: u32,
    /// Whether a folding device is closed or open. `None` on a device with
    /// one screen.
    pub fold: Option<Fold>,
}

impl Screen {
    /// The interface's size, which swaps the panel's sides in landscape.
    pub fn size(&self) -> Size {
        match self.rotation {
            Rotation::Upright | Rotation::UpsideDown => self.panel,
            Rotation::Counterclockwise | Rotation::Clockwise => Size {
                width: self.panel.height,
                height: self.panel.width,
            },
        }
    }

    pub fn bounds(&self) -> Rect {
        let size = self.size();
        Rect::new(0.0, 0.0, size.width, size.height)
    }

    pub fn contains(&self, point: Point) -> bool {
        let size = self.size();
        (0.0..=size.width).contains(&point.x) && (0.0..=size.height).contains(&point.y)
    }

    /// Where `point` is on the panel. A point beyond the screen lands on its
    /// edge, where a finger dragged off a real screen is last felt.
    pub fn to_panel(&self, point: Point) -> PanelPoint {
        let size = self.size();
        let x = (point.x / size.width).clamp(0.0, 1.0);
        let y = (point.y / size.height).clamp(0.0, 1.0);
        let (x, y) = match self.rotation {
            Rotation::Upright => (x, y),
            Rotation::Counterclockwise => (y, 1.0 - x),
            Rotation::UpsideDown => (1.0 - x, 1.0 - y),
            Rotation::Clockwise => (1.0 - y, x),
        };
        PanelPoint { x, y }
    }

    /// Where an area given in points of the unrotated panel is on the
    /// interface.
    pub fn from_panel(&self, area: Rect) -> Rect {
        let Rect {
            x,
            y,
            width,
            height,
        } = area;
        let right = self.panel.width - x - width;
        let below = self.panel.height - y - height;
        match self.rotation {
            Rotation::Upright => area,
            Rotation::Counterclockwise => Rect::new(below, x, height, width),
            Rotation::UpsideDown => Rect::new(right, below, width, height),
            Rotation::Clockwise => Rect::new(y, right, height, width),
        }
    }

    /// The panel's edge that the interface's `edge` lies along.
    pub fn to_panel_edge(&self, edge: Edge) -> Edge {
        const CLOCKWISE: [Edge; 4] = [Edge::Top, Edge::Right, Edge::Bottom, Edge::Left];
        let turns = match self.rotation {
            Rotation::Upright => 0,
            Rotation::Counterclockwise => 3,
            Rotation::UpsideDown => 2,
            Rotation::Clockwise => 1,
        };
        let index = CLOCKWISE.iter().position(|&e| e == edge).unwrap_or(0);
        CLOCKWISE[(index + turns) % 4]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(rotation: Rotation) -> Screen {
        Screen {
            panel: Size {
                width: 400.0,
                height: 800.0,
            },
            scale: 3.0,
            rotation,
            digitizer: 0,
            fold: None,
        }
    }

    fn panel(rotation: Rotation, x: f64, y: f64) -> (f64, f64) {
        let p = screen(rotation).to_panel(Point::new(x, y));
        (p.x, p.y)
    }

    #[test]
    fn a_rotated_interfaces_corner_lands_on_the_panel_corner_it_is_shown_at() {
        assert_eq!(panel(Rotation::Upright, 0.0, 0.0), (0.0, 0.0));
        assert_eq!(panel(Rotation::Counterclockwise, 0.0, 0.0), (0.0, 1.0));
        assert_eq!(panel(Rotation::UpsideDown, 0.0, 0.0), (1.0, 1.0));
        assert_eq!(panel(Rotation::Clockwise, 0.0, 0.0), (1.0, 0.0));
        assert_eq!(panel(Rotation::Counterclockwise, 800.0, 400.0), (1.0, 0.0));
    }

    #[test]
    fn an_area_of_the_panel_is_found_again_through_the_interface() {
        for rotation in [
            Rotation::Upright,
            Rotation::Counterclockwise,
            Rotation::UpsideDown,
            Rotation::Clockwise,
        ] {
            let screen = screen(rotation);
            let area = Rect::new(40.0, 600.0, 60.0, 20.0);
            let on_interface = screen.from_panel(area);
            assert!(screen.bounds().intersection(&on_interface) == Some(on_interface));
            let PanelPoint { x, y } = screen.to_panel(on_interface.center());
            let back = Point::new(x * 400.0, y * 800.0);
            assert!((back.x - area.center().x).abs() < 1e-9, "{rotation:?}");
            assert!((back.y - area.center().y).abs() < 1e-9, "{rotation:?}");
        }
    }

    #[test]
    fn an_edge_and_the_points_along_it_agree_in_every_rotation() {
        for rotation in [
            Rotation::Upright,
            Rotation::Counterclockwise,
            Rotation::UpsideDown,
            Rotation::Clockwise,
        ] {
            let screen = screen(rotation);
            let size = screen.size();
            let middle = |edge| match edge {
                Edge::Top => Point::new(size.width / 2.0, 0.0),
                Edge::Bottom => Point::new(size.width / 2.0, size.height),
                Edge::Left => Point::new(0.0, size.height / 2.0),
                Edge::Right => Point::new(size.width, size.height / 2.0),
            };
            for edge in [Edge::Top, Edge::Right, Edge::Bottom, Edge::Left] {
                let p = screen.to_panel(middle(edge));
                let expected = match screen.to_panel_edge(edge) {
                    Edge::Top => (0.5, 0.0),
                    Edge::Bottom => (0.5, 1.0),
                    Edge::Left => (0.0, 0.5),
                    Edge::Right => (1.0, 0.5),
                };
                assert_eq!((p.x, p.y), expected, "{rotation:?} {edge:?}");
            }
        }
    }
}
