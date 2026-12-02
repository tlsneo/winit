//! Queries over the original application's immutable adopted layout.
use crate::platform::macos::{MacOSImeGeometry, MacOSImeQuery};
use std::ops::Range;

pub(super) fn bytes(text: &str, range: Range<usize>) -> Option<Range<usize>> {
    fn byte(text: &str, units: usize) -> Option<usize> {
        let mut count = 0;
        for (index, scalar) in text.char_indices() {
            if count == units {
                return Some(index);
            }
            count += scalar.len_utf16();
            if count > units {
                return None;
            }
        }
        (count == units).then_some(text.len())
    }
    if range.start > range.end {
        return None;
    }
    Some(byte(text, range.start)?..byte(text, range.end)?)
}

impl MacOSImeQuery {
    pub(super) fn selected_range(&self) -> Range<usize> {
        let [(a, _), (b, _)] = self.selection;
        a.min(b)..a.max(b)
    }

    pub(super) fn substring(&self, range: Range<usize>) -> Option<&str> {
        self.text.get(bytes(&self.text, range)?)
    }

    pub(super) fn first_rect(&self, range: Range<usize>) -> Option<(Range<usize>, [f64; 4])> {
        bytes(&self.text, range.clone())?;
        if range.is_empty() {
            let affinity = self
                .selection
                .iter()
                .rev()
                .find(|(index, _)| *index == range.start)
                .map_or(1, |(_, affinity)| *affinity);
            return Some((range.clone(), self.caret_rect(range.start, affinity, None)?));
        }
        self.geometry.iter().find_map(|item| match item {
            MacOSImeGeometry::Cluster { range: fragment, rect, .. }
                if fragment.contains(&range.start) =>
            {
                Some((fragment.clone(), *rect))
            },
            _ => None,
        })
    }

    fn caret_rect(&self, index: usize, affinity: u8, line: Option<usize>) -> Option<[f64; 4]> {
        let mut unique = None;
        let mut ambiguous = false;
        for item in &self.geometry {
            if let MacOSImeGeometry::Caret {
                index: actual,
                affinity: side,
                line: actual_line,
                rect,
            } = item
            {
                if *actual != index || !line.map_or(true, |line| line == *actual_line) {
                    continue;
                }
                if *side == affinity {
                    return Some(*rect);
                }
                ambiguous |= unique.is_some_and(|previous| previous != *rect);
                unique = Some(*rect);
            }
        }
        if ambiguous {
            None
        } else {
            unique
        }
    }

    pub(super) fn hit_test(&self, point: [f64; 2]) -> Option<usize> {
        if !point.into_iter().all(f64::is_finite) {
            return None;
        }
        let contains = |rect: [f64; 4]| {
            point[0] >= rect[0] && point[0] <= rect[2] && point[1] >= rect[1] && point[1] <= rect[3]
        };
        let distance = |rect: [f64; 4]| {
            let x = point[0] - point[0].clamp(rect[0], rect[2]);
            let y = point[1] - point[1].clamp(rect[1], rect[3]);
            x * x + y * y
        };
        let mut hit = None;
        for item in &self.geometry {
            let MacOSImeGeometry::Cluster { range, line, rect } = item else { continue };
            if !contains(*rect) {
                continue;
            }
            let start = self.caret_rect(range.start, 1, Some(*line))?;
            let end = self.caret_rect(range.end, 0, Some(*line))?;
            let index = if distance(start) <= distance(end) { range.start } else { range.end };
            if hit.is_some_and(|previous| previous != index) {
                return None;
            }
            hit = Some(index);
        }
        if hit.is_none() {
            for item in &self.geometry {
                if let MacOSImeGeometry::Caret { index, rect, .. } = item {
                    if contains(*rect) {
                        if hit.is_some_and(|previous| previous != *index) {
                            return None;
                        }
                        hit = Some(*index);
                    }
                }
            }
        }
        hit
    }

    // Validate only the cross-crate data boundary. Native geometry must not
    // panic on a malformed or non-finite rectangle.
    pub(super) fn valid(&self) -> bool {
        let mut boundaries = vec![0];
        for scalar in self.text.chars() {
            boundaries.push(boundaries.last().copied().unwrap() + scalar.len_utf16());
        }
        let boundary = |index| boundaries.binary_search(&index).is_ok();
        let valid_range = |range: &Range<usize>| {
            range.start <= range.end && boundary(range.start) && boundary(range.end)
        };
        self.selection.iter().all(|(index, affinity)| *affinity <= 1 && boundary(*index))
            && self.marked.as_ref().map_or(true, valid_range)
            && self.geometry.iter().all(|item| {
                let rect = match item {
                    MacOSImeGeometry::Cluster { range, rect, .. } => {
                        if range.is_empty() || !valid_range(range) {
                            return false;
                        }
                        rect
                    },
                    MacOSImeGeometry::Caret { index, affinity, rect, .. } => {
                        if *affinity > 1 || !boundary(*index) {
                            return false;
                        }
                        rect
                    },
                };
                rect.iter().all(|value| value.is_finite())
                    && rect[0] <= rect[2]
                    && rect[1] <= rect[3]
            })
    }
}
