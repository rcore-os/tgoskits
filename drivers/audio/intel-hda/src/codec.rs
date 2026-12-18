//! Analog paths from output pins to DACs and from ADCs to input pins.
use alloc::vec::Vec;

use crate::{Error, Result};

const MAX_AMP_CONNECTIONS: usize = 16;

pub trait Verbs {
    fn verb(&mut self, codec: u8, node: u8, operation: u16, payload: u16) -> Result<u32>;
}
/// HDA codec audio widget discovered during function enumeration.
#[derive(Clone, Debug)]
pub struct Widget {
    /// One-based audio widget node address reported by the codec function.
    pub node: u8,
    /// Raw audio-widget capability flags reported for this node.
    pub caps: u32,
    /// Pin capability flags, or zero when this node is not a pin widget.
    pub pin_caps: u32,
    /// Pin configuration defaults, or zero when this node is not a pin widget.
    pub config: u32,
    /// Connected upstream widget node addresses in traversal order.
    pub connections: Vec<u8>,
}
impl Widget {
    fn kind(&self) -> u32 {
        (self.caps >> 20) & 15
    }
}
/// Selected HDA stream path and the codec function that owns it.
#[derive(Clone, Debug)]
pub struct Route {
    /// Codec address hosting the selected audio function.
    pub codec: u8,
    /// Audio function node that owns the selected converter.
    pub function: u8,
    /// Vendor identifier reported by the codec's root node.
    pub vendor: u32,
    /// Widgets in route traversal order; playback paths end at the converter,
    /// while capture paths start at it.
    pub path: Vec<Widget>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum PathDirection {
    Playback,
    Capture,
}

impl PathDirection {
    pub const fn from_index(index: usize) -> Self {
        if index == 0 {
            Self::Playback
        } else {
            Self::Capture
        }
    }

    fn converter(self, path: &[Widget]) -> Option<&Widget> {
        match self {
            Self::Playback => path.last(),
            Self::Capture => path.first(),
        }
    }
}
fn parameter(v: &mut impl Verbs, c: u8, n: u8, p: u16) -> Result<u32> {
    v.verb(c, n, 0xf00, p)
}
fn children(v: &mut impl Verbs, c: u8, n: u8) -> Result<core::ops::Range<u16>> {
    let value = parameter(v, c, n, 4)?;
    let start = ((value >> 16) & 255) as u16;
    let count = (value & 255) as u16;
    if start + count > 128 {
        return Err(Error::InvalidParam);
    }
    Ok(start..start + count)
}
fn connections(v: &mut impl Verbs, c: u8, n: u8) -> Result<Vec<u8>> {
    let format = parameter(v, c, n, 0x0e)?;
    let count = (format & 127) as usize;
    let long = format & 128 != 0;
    let per = if long { 2 } else { 4 };
    let bits = if long { 16 } else { 8 };
    let mut list = Vec::new();
    for base in (0..count).step_by(per) {
        let value = v.verb(c, n, 0xf02, base as u16)?;
        for index in 0..per.min(count - base) {
            let raw = (value >> (index * bits)) & if long { 65535 } else { 255 };
            let range = raw & if long { 32768 } else { 128 } != 0;
            let target = raw & if long { 32767 } else { 127 };
            if target == 0 || target > 127 {
                return Err(Error::InvalidParam);
            }
            if range {
                let previous = *list.last().ok_or(Error::InvalidParam)?;
                if target <= u32::from(previous) {
                    return Err(Error::InvalidParam);
                }
                for node in previous + 1..=target as u8 {
                    list.push(node);
                }
            } else {
                list.push(target as u8);
            }
            if list.len() > 32 {
                return Err(Error::Unsupported);
            }
        }
    }
    Ok(list)
}

fn read_widgets(v: &mut impl Verbs, codec: u8, function: u8) -> Result<Vec<Widget>> {
    let mut nodes = Vec::new();
    for node in children(v, codec, function)? {
        let n = node as u8;
        let caps = parameter(v, codec, n, 9)?;
        let pin = (caps >> 20) & 15 == 4;
        nodes.push(Widget {
            node: n,
            caps,
            pin_caps: if pin { parameter(v, codec, n, 0xc)? } else { 0 },
            config: if pin { v.verb(codec, n, 0xf1c, 0)? } else { 0 },
            connections: if caps & (1 << 8) != 0 {
                connections(v, codec, n)?
            } else {
                Vec::new()
            },
        });
    }
    Ok(nodes)
}
fn walk(
    nodes: &[Widget],
    node: u8,
    target: impl Fn(&Widget) -> bool + Copy,
    blocked: &[Widget],
    visited: &mut [bool; 128],
    path: &mut Vec<Widget>,
) -> bool {
    if visited[usize::from(node)] || path.len() == 32 {
        return false;
    }
    let Some(widget) = nodes.iter().find(|w| w.node == node) else {
        return false;
    };
    if widget.caps & (1 << 9) != 0 || blocked.iter().any(|other| other.node == node) {
        return false;
    }
    visited[usize::from(node)] = true;
    path.push(widget.clone());
    if target(widget) {
        return true;
    }
    if [2, 3].contains(&widget.kind()) || (path.len() == 1 && [1, 4].contains(&widget.kind())) {
        for upstream in &widget.connections {
            if walk(nodes, *upstream, target, blocked, visited, path) {
                return true;
            }
        }
    }
    path.pop();
    false
}

fn output_paths(nodes: &[Widget]) -> impl Iterator<Item = Vec<Widget>> {
    // Prefer headphones, then speakers/line out, never a digital pin.
    [2, 1, 0].into_iter().flat_map(move |device| {
        nodes.iter().filter_map(move |pin| {
            if !is_pin(pin, device, 1 << 4) {
                return None;
            }
            find_path(
                nodes,
                pin.node,
                |widget| widget.kind() == 0 && widget.caps & 1 != 0,
                &[],
            )
        })
    })
}

fn input_paths<'a>(
    nodes: &'a [Widget],
    blocked: &'a [Widget],
) -> impl Iterator<Item = Vec<Widget>> + 'a {
    // Prefer a microphone, then line-in and auxiliary input.
    [10, 8, 9].into_iter().flat_map(move |device| {
        nodes.iter().filter_map(move |adc| {
            if adc.kind() != 1 || adc.caps & 1 == 0 {
                return None;
            }
            find_path(nodes, adc.node, |pin| is_pin(pin, device, 1 << 5), blocked)
        })
    })
}

fn is_pin(widget: &Widget, device: u32, capability: u32) -> bool {
    widget.kind() == 4
        && widget.pin_caps & capability != 0
        && (widget.config >> 20) & 15 == device
        && widget.config >> 30 != 1
}

fn find_path(
    nodes: &[Widget],
    start: u8,
    target: impl Fn(&Widget) -> bool + Copy,
    blocked: &[Widget],
) -> Option<Vec<Widget>> {
    let mut path = Vec::new();
    walk(nodes, start, target, blocked, &mut [false; 128], &mut path).then_some(path)
}

#[cfg(test)]
pub fn find_route(nodes: &[Widget]) -> Option<Vec<Widget>> {
    output_paths(nodes).next()
}

fn supports_pcm(v: &mut impl Verbs, codec: u8, function: u8, converter: &Widget) -> Result<bool> {
    let format_node = if converter.caps & 16 != 0 {
        converter.node
    } else {
        function
    };
    let pcm = parameter(v, codec, format_node, 0xa)?;
    Ok(pcm & (1 << 6) != 0
        && pcm & (1 << 17) != 0
        && parameter(v, codec, format_node, 0xb)? & 1 != 0)
}

fn select_route(
    v: &mut impl Verbs,
    codec: u8,
    function: u8,
    vendor: u32,
    paths: impl Iterator<Item = Vec<Widget>>,
    direction: PathDirection,
) -> Result<Option<Route>> {
    for path in paths {
        let converter = direction.converter(&path).ok_or(Error::BadState)?;
        if supports_pcm(v, codec, function, converter)? && valid_amp_indexes(&path) {
            return Ok(Some(Route {
                codec,
                function,
                vendor,
                path,
            }));
        }
    }
    Ok(None)
}

pub fn enumerate(
    v: &mut impl Verbs,
    present: u16,
    supported: [bool; 2],
) -> Result<[Option<Route>; 2]> {
    let mut routes: [Option<Route>; 2] = [None, None];
    for c in 0..15 {
        if present & (1 << c) == 0 {
            continue;
        }
        let vendor = parameter(v, c, 0, 0)?;
        for function in children(v, c, 0)? {
            let f = function as u8;
            if parameter(v, c, f, 5)? & 255 != 1 {
                continue;
            }
            let nodes = read_widgets(v, c, f)?;
            if supported[0] && routes[0].is_none() {
                routes[0] = select_route(
                    v,
                    c,
                    f,
                    vendor,
                    output_paths(&nodes),
                    PathDirection::Playback,
                )?;
            }
            if supported[1] && routes[1].is_none() {
                let blocked = routes[0]
                    .as_ref()
                    .filter(|route| route.codec == c && route.function == f)
                    .map_or(&[][..], |route| &route.path);
                routes[1] = select_route(
                    v,
                    c,
                    f,
                    vendor,
                    input_paths(&nodes, blocked),
                    PathDirection::Capture,
                )?;
            }
            if (0..2).all(|index| !supported[index] || routes[index].is_some()) {
                return Ok(routes);
            }
        }
    }
    if routes.iter().all(Option::is_none) {
        Err(Error::Unsupported)
    } else {
        Ok(routes)
    }
}

fn unmute(
    v: &mut impl Verbs,
    c: u8,
    node: u8,
    input: bool,
    index: u16,
    function: u8,
    override_caps: bool,
) -> Result {
    let caps = parameter(
        v,
        c,
        if override_caps { node } else { function },
        if input { 0xd } else { 0x12 },
    )?;
    let gain = (caps & 127).min((caps >> 8) & 127) as u16;
    v.verb(
        c,
        node,
        0x300,
        (if input { 0x4000 } else { 0x8000 }) | 0x3000 | (index << 8) | gain,
    )?;
    Ok(())
}
fn valid_amp_indexes(path: &[Widget]) -> bool {
    // Set Amp's per-connection index is only four bits wide.
    path.iter()
        .take(path.len().saturating_sub(1))
        .all(|widget| widget.caps & 2 == 0 || widget.connections.len() <= MAX_AMP_CONNECTIONS)
}

pub fn configure(v: &mut impl Verbs, route: &Route, direction: PathDirection, tag: u16) -> Result {
    if !valid_amp_indexes(&route.path) {
        return Err(Error::Unsupported);
    }

    let c = route.codec;
    v.verb(c, route.function, 0x705, 0)?;
    for (index, w) in route.path.iter().enumerate() {
        if w.caps & (1 << 10) != 0 {
            v.verb(c, w.node, 0x705, 0)?;
        }
        if let Some(next) = route.path.get(index + 1) {
            let selected = w
                .connections
                .iter()
                .position(|n| *n == next.node)
                .ok_or(Error::BadState)?;
            if w.kind() != 2 && w.connections.len() > 1 {
                v.verb(c, w.node, 0x701, selected as u16)?;
            }
            if w.caps & 2 != 0 {
                for i in 0..w.connections.len() {
                    if i != selected {
                        v.verb(c, w.node, 0x300, 0x7080 | ((i as u16) << 8))?;
                    }
                }
                unmute(
                    v,
                    c,
                    w.node,
                    true,
                    selected as u16,
                    route.function,
                    w.caps & 8 != 0,
                )?;
            }
        }
        if w.caps & 4 != 0 {
            unmute(v, c, w.node, false, 0, route.function, w.caps & 8 != 0)?;
        }
        if w.kind() == 4 {
            match direction {
                PathDirection::Playback => {
                    v.verb(
                        c,
                        w.node,
                        0x707,
                        0x40 | if w.pin_caps & 8 != 0 { 0x80 } else { 0 },
                    )?;
                    if w.pin_caps & (1 << 16) != 0 {
                        v.verb(c, w.node, 0x70c, 2)?;
                    }
                }
                PathDirection::Capture => {
                    // Enable a supported bias for a microphone pin.
                    let microphone = (w.config >> 20) & 15 == 10;
                    let bias = if microphone && w.pin_caps & (1 << 12) != 0 {
                        4
                    } else if microphone && w.pin_caps & (1 << 9) != 0 {
                        1
                    } else {
                        0
                    };
                    v.verb(c, w.node, 0x707, 0x20 | bias)?;
                }
            }
        }
    }
    let converter = direction
        .converter(&route.path)
        .ok_or(Error::InvalidParam)?;
    v.verb(c, converter.node, 0x200, crate::desc::FORMAT)?;
    v.verb(c, converter.node, 0x706, tag << 4)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingVerbs(Vec<(u8, u8, u16, u16)>);

    impl Verbs for RecordingVerbs {
        fn verb(&mut self, codec: u8, node: u8, operation: u16, payload: u16) -> Result<u32> {
            self.0.push((codec, node, operation, payload));
            Ok(0)
        }
    }

    #[test]
    fn configuration_rejects_input_amp_lists_wider_than_the_verb_index() {
        let route = Route {
            codec: 0,
            function: 1,
            vendor: 0,
            path: alloc::vec![
                Widget {
                    node: 1,
                    caps: (4 << 20) | (1 << 8),
                    pin_caps: 1 << 4,
                    config: 0,
                    connections: alloc::vec![2],
                },
                Widget {
                    node: 2,
                    caps: (3 << 20) | (1 << 1) | (1 << 8),
                    pin_caps: 0,
                    config: 0,
                    connections: alloc::vec![
                        4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 3,
                    ],
                },
                Widget {
                    node: 3,
                    caps: 1,
                    pin_caps: 0,
                    config: 0,
                    connections: alloc::vec![],
                },
            ],
        };
        let mut verbs = RecordingVerbs(alloc::vec::Vec::new());

        assert_eq!(
            configure(&mut verbs, &route, PathDirection::Playback, 1),
            Err(Error::Unsupported)
        );
        assert!(
            verbs.0.is_empty(),
            "reject before partially programming the route"
        );
    }
}
