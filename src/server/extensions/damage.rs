//! DAMAGE extension (version 1.1): damage tracking with DamageNotify events.
//!
//! Drawing requests report the area they touch through `add_damage` (core
//! drawing is reported by `observe_core_request`, extension drawing by the
//! extension handlers). Damage objects accumulate damage regions and emit
//! DamageNotify events according to their report level.

use super::region::{Rect, Region};
use super::wire::{err, error, r32, r8, Buf};
use super::{
    drawable_geometry, queue_to, xfixes, DAMAGE_ERROR_BASE, DAMAGE_EVENT_BASE, DAMAGE_MAJOR,
};
use crate::server::Server;
use std::collections::HashMap;

pub const LEVEL_RAW: u8 = 0;
pub const LEVEL_DELTA: u8 = 1;
pub const LEVEL_BOUNDING_BOX: u8 = 2;
pub const LEVEL_NON_EMPTY: u8 = 3;

#[derive(Debug, Clone)]
pub struct DamageObj {
    pub drawable: u32,
    pub level: u8,
    pub region: Region,
    pub client: u32,
}

#[derive(Debug, Default)]
pub struct DamageState {
    pub objs: HashMap<u32, DamageObj>,
}

impl DamageState {
    /// Whether `id` names a damage object
    pub(crate) fn id_in_use(&self, id: u32) -> bool {
        self.objs.contains_key(&id)
    }

    pub fn client_gone(&mut self, client: u32) {
        self.objs.retain(|_, o| o.client != client);
    }

    pub fn retain_drawables<F: Fn(u32) -> bool>(&mut self, alive: F) {
        self.objs.retain(|_, o| alive(o.drawable));
    }
}

pub fn encode_damage_notify(
    level: u8,
    more: bool,
    drawable: u32,
    damage: u32,
    area: Rect,
    geometry: (i16, i16, u16, u16),
    time: u32,
) -> Vec<u8> {
    let (ax, ay, aw, ah) = area.to_wire();
    let mut b = Buf::new();
    b.u8(DAMAGE_EVENT_BASE)
        .u8(level | if more { 0x80 } else { 0 })
        .u16(0)
        .u32(drawable)
        .u32(damage)
        .u32(time)
        .i16(ax)
        .i16(ay)
        .u16(aw)
        .u16(ah)
        .i16(geometry.0)
        .i16(geometry.1)
        .u16(geometry.2)
        .u16(geometry.3);
    b.finish_event()
}

/// Areas to report for `added` damage given the previous damage region.
/// Returns the rectangles to send (one event each).
pub fn report_rects(level: u8, before: &Region, added: &Region, after: &Region) -> Vec<Rect> {
    match level {
        LEVEL_RAW => added.rects().to_vec(),
        LEVEL_DELTA => added.subtract(before).rects().to_vec(),
        LEVEL_BOUNDING_BOX => {
            if after.is_empty() || (!before.is_empty() && before.extents() == after.extents()) {
                vec![]
            } else {
                vec![after.extents()]
            }
        }
        _ => {
            if before.is_empty() && !after.is_empty() {
                vec![after.extents()]
            } else {
                vec![]
            }
        }
    }
}

fn send_reports(server: &mut Server, damage: u32, rects: Vec<Rect>) {
    let Some(obj) = server.ext.damage.objs.get(&damage) else {
        return;
    };
    let (drawable, level, client) = (obj.drawable, obj.level, obj.client);
    let geom = drawable_geometry(server, drawable).unwrap_or((0, 0, 0, 0));
    let time = server.server_time();
    let n = rects.len();
    for (i, r) in rects.into_iter().enumerate() {
        let ev = encode_damage_notify(level, i + 1 < n, drawable, damage, r, geom, time);
        queue_to(server, client, ev);
    }
}

/// Record damage on `drawable` (region in drawable coordinates). Damage on a
/// window is also reported to damage objects on its ancestors.
pub fn add_damage(server: &mut Server, drawable: u32, region: &Region) {
    if server.ext.damage.objs.is_empty() || region.is_empty() {
        return;
    }
    // (drawable, offset of `drawable` in its coordinates)
    let mut targets: Vec<(u32, i32, i32)> = vec![(drawable, 0, 0)];
    if server.get_pixmap_info(drawable).is_none() {
        let (mut dx, mut dy) = (0i32, 0i32);
        let mut w = crate::protocol::Window::new(drawable);
        while let Some(info) = server.get_window_info(w) {
            dx += info.x as i32 + info.border_width as i32;
            dy += info.y as i32 + info.border_width as i32;
            w = info.parent;
            targets.push((w.id().get(), dx, dy));
            if targets.len() > 256 {
                break;
            }
        }
    }
    let ids: Vec<(u32, i32, i32)> = server
        .ext
        .damage
        .objs
        .iter()
        .filter_map(|(&id, o)| {
            targets
                .iter()
                .find(|t| t.0 == o.drawable)
                .map(|t| (id, t.1, t.2))
        })
        .collect();
    for (id, dx, dy) in ids {
        let d = server.ext.damage.objs[&id].drawable;
        let (_, _, w, h) = drawable_geometry(server, d).unwrap_or((0, 0, 0, 0));
        let bounds = Region::from_rect(Rect::new(0, 0, w as i32, h as i32));
        let added = region.translated(dx, dy).intersect(&bounds);
        if added.is_empty() {
            continue;
        }
        let obj = server.ext.damage.objs.get_mut(&id).unwrap();
        let before = obj.region.clone();
        obj.region = obj.region.union(&added);
        let rects = report_rects(obj.level, &before, &added, &obj.region);
        send_reports(server, id, rects);
    }
}

/// Damage a rectangle of a drawable.
pub fn add_damage_rect(server: &mut Server, drawable: u32, r: Rect) {
    if server.ext.damage.objs.is_empty() {
        return;
    }
    add_damage(server, drawable, &Region::from_rect(r));
}

/// Damage a whole drawable.
pub fn add_damage_whole(server: &mut Server, drawable: u32) {
    if server.ext.damage.objs.is_empty() {
        return;
    }
    if let Some((_, _, w, h)) = drawable_geometry(server, drawable) {
        add_damage_rect(server, drawable, Rect::new(0, 0, w as i32, h as i32));
    }
}

pub fn encode_query_version(seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.u32(1).u32(1);
    b.finish_reply()
}

pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, DAMAGE_MAJOR);
    match minor {
        0 => out.extend(encode_query_version(seq)),
        1 => {
            // Create: damage, drawable, level
            let (id, drawable, level) = (r32(data, 0), r32(data, 4), r8(data, 8));
            if server.resource_id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            if drawable_geometry(server, drawable).is_none() {
                return out.extend(bad(err::BAD_DRAWABLE, drawable));
            }
            if level > LEVEL_NON_EMPTY {
                return out.extend(bad(err::BAD_VALUE, level as u32));
            }
            server.ext.damage.objs.insert(
                id,
                DamageObj {
                    drawable,
                    level,
                    region: Region::empty(),
                    client,
                },
            );
        }
        2 => {
            let id = r32(data, 0);
            if server.ext.damage.objs.remove(&id).is_none() {
                out.extend(bad(DAMAGE_ERROR_BASE, id));
            }
        }
        3 => {
            // Subtract: damage, repair, parts
            let (id, repair, parts) = (r32(data, 0), r32(data, 4), r32(data, 8));
            let Some(obj) = server.ext.damage.objs.get(&id) else {
                return out.extend(bad(DAMAGE_ERROR_BASE, id));
            };
            let current = obj.region.clone();
            let level = obj.level;
            for r in [repair, parts] {
                if r != 0 && xfixes::region(server, r).is_none() {
                    return out.extend(error(
                        super::XFIXES_ERROR_BASE,
                        seq,
                        r,
                        minor as u16,
                        DAMAGE_MAJOR,
                    ));
                }
            }
            let remaining = if repair == 0 {
                if parts != 0 {
                    xfixes::set_region(server, parts, current.clone());
                }
                Region::empty()
            } else {
                let rep = xfixes::region(server, repair).unwrap().clone();
                if parts != 0 {
                    xfixes::set_region(server, parts, current.intersect(&rep));
                }
                current.subtract(&rep)
            };
            server.ext.damage.objs.get_mut(&id).unwrap().region = remaining.clone();
            if !remaining.is_empty() {
                let rects = match level {
                    LEVEL_RAW | LEVEL_DELTA => remaining.rects().to_vec(),
                    _ => vec![remaining.extents()],
                };
                send_reports(server, id, rects);
            }
        }
        4 => {
            // Add: drawable, region
            let (drawable, rid) = (r32(data, 0), r32(data, 4));
            if drawable_geometry(server, drawable).is_none() {
                return out.extend(bad(err::BAD_DRAWABLE, drawable));
            }
            let Some(region) = xfixes::region(server, rid).cloned() else {
                return out.extend(error(
                    super::XFIXES_ERROR_BASE,
                    seq,
                    rid,
                    minor as u16,
                    DAMAGE_MAJOR,
                ));
            };
            add_damage(server, drawable, &region);
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::extensions::wire::r16;

    #[test]
    fn notify_layout() {
        let e = encode_damage_notify(
            LEVEL_DELTA,
            true,
            0x200,
            0x300,
            Rect::new(1, 2, 3, 4),
            (5, 6, 7, 8),
            9,
        );
        assert_eq!(e.len(), 32);
        assert_eq!(e[0], DAMAGE_EVENT_BASE);
        assert_eq!(e[1], 0x81);
        assert_eq!(r32(&e, 4), 0x200);
        assert_eq!(r32(&e, 8), 0x300);
        assert_eq!(
            (r16(&e, 16), r16(&e, 18), r16(&e, 20), r16(&e, 22)),
            (1, 2, 3, 4)
        );
        assert_eq!(
            (r16(&e, 24), r16(&e, 26), r16(&e, 28), r16(&e, 30)),
            (5, 6, 7, 8)
        );
    }

    #[test]
    fn report_levels() {
        let empty = Region::empty();
        let a = Region::from_rect(Rect::new(0, 0, 10, 10));
        let b = Region::from_rect(Rect::new(5, 0, 10, 10));
        let ab = a.union(&b);
        assert_eq!(report_rects(LEVEL_RAW, &a, &b, &ab), b.rects().to_vec());
        assert_eq!(
            report_rects(LEVEL_DELTA, &a, &b, &ab),
            vec![Rect::new(10, 0, 5, 10)]
        );
        assert_eq!(
            report_rects(LEVEL_BOUNDING_BOX, &a, &b, &ab),
            vec![Rect::new(0, 0, 15, 10)]
        );
        assert!(report_rects(LEVEL_BOUNDING_BOX, &ab, &a, &ab).is_empty());
        assert_eq!(report_rects(LEVEL_NON_EMPTY, &empty, &a, &a).len(), 1);
        assert!(report_rects(LEVEL_NON_EMPTY, &a, &b, &ab).is_empty());
    }

    #[test]
    fn query_version_layout() {
        let r = encode_query_version(3);
        assert_eq!(r.len(), 32);
        assert_eq!((r32(&r, 8), r32(&r, 12)), (1, 1));
    }
}
