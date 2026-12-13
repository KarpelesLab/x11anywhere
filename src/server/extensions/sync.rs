//! SYNC extension (version 3.1): counters, alarms, Await and fences.
//!
//! Counters are 64-bit values owned by a client, or system counters owned
//! by the server: SERVERTIME (milliseconds since the server started) and
//! IDLETIME (milliseconds since the last input event), advanced by `tick`
//! (called whenever backend events are polled) and on input.
//!
//! Every counter change checks the triggers waiting on it: Await requests
//! and alarms. A client whose Await (or AwaitFence) is not satisfied at once
//! is *blocked*: its connection thread stops processing requests (see
//! `Server::client_blocked`, checked by the listener) until another client
//! changes the counter, a system counter advances, the counter is destroyed
//! or the fence is triggered. The server itself keeps running. While
//! blocked, the listener still reads ahead from the client's socket so a
//! hang-up (or KillClient) releases the client and its resources at once.
//!
//! Alarms follow the X.Org semantics (`SyncAlarmTriggerFired`): when the
//! trigger fires the test value advances by `delta` until the trigger is
//! false again (or the alarm becomes Inactive), and AlarmNotify events go
//! to every client that selected events on the alarm.

use super::wire::{err, error, r32, r8, Buf};
use super::{queue_to, SYNC_MAJOR};
use crate::server::Server;
use std::collections::{BTreeSet, HashMap};
use std::time::Instant;

/// First event code (CounterNotify; AlarmNotify is +1) and error code
/// (Counter; Alarm is +1, Fence +2), as registered in `init_extensions`
pub const SYNC_EVENT_BASE: u8 = 83;
pub const SYNC_ERROR_BASE: u8 = 129;
const BAD_COUNTER: u8 = SYNC_ERROR_BASE;
const BAD_ALARM: u8 = SYNC_ERROR_BASE + 1;
const BAD_FENCE: u8 = SYNC_ERROR_BASE + 2;

/// System counter XIDs (server resource range)
pub const SERVERTIME: u32 = 0x00f0_0001;
pub const IDLETIME: u32 = 0x00f0_0002;

// VALUETYPE
const ABSOLUTE: u32 = 0;
const RELATIVE: u32 = 1;
// TESTTYPE
const POSITIVE_TRANSITION: u32 = 0;
const NEGATIVE_TRANSITION: u32 = 1;
const POSITIVE_COMPARISON: u32 = 2;
const NEGATIVE_COMPARISON: u32 = 3;
// ALARMSTATE
const ACTIVE: u8 = 0;
const INACTIVE: u8 = 1;
const DESTROYED: u8 = 2;

// CreateAlarm / ChangeAlarm value-mask bits
const CA_COUNTER: u32 = 1 << 0;
const CA_VALUE_TYPE: u32 = 1 << 1;
const CA_VALUE: u32 = 1 << 2;
const CA_TEST_TYPE: u32 = 1 << 3;
const CA_DELTA: u32 = 1 << 4;
const CA_EVENTS: u32 = 1 << 5;

#[derive(Debug, Clone)]
struct Counter {
    value: i64,
    /// Owning client (0 = system counter)
    owner: u32,
}

/// A trigger: a counter, a test value and a test type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Trigger {
    /// Counter (0 = None)
    counter: u32,
    value_type: u32,
    /// Value as given by the client (absolute or relative)
    wait_value: i64,
    /// Absolute test value
    test_value: i64,
    test_type: u32,
}

impl Trigger {
    /// Whether the trigger is TRUE after the counter went from `old` to `new`
    fn check(&self, old: i64, new: i64) -> bool {
        let t = self.test_value;
        match self.test_type {
            POSITIVE_TRANSITION => old < t && new >= t,
            NEGATIVE_TRANSITION => old > t && new <= t,
            POSITIVE_COMPARISON => new >= t,
            _ => new <= t,
        }
    }

    fn positive(&self) -> bool {
        matches!(self.test_type, POSITIVE_TRANSITION | POSITIVE_COMPARISON)
    }
}

#[derive(Debug, Clone)]
struct Alarm {
    owner: u32,
    trigger: Trigger,
    delta: i64,
    state: u8,
    /// Clients that receive AlarmNotify events
    clients: BTreeSet<u32>,
}

#[derive(Debug, Clone)]
struct Fence {
    owner: u32,
    triggered: bool,
}

/// What a blocked client waits for
#[derive(Debug, Clone)]
enum Wait {
    /// Await: (trigger, event threshold); satisfied when any trigger fires
    Counters(Vec<(Trigger, i64)>),
    /// AwaitFence: satisfied when any fence is triggered (or destroyed)
    Fences(Vec<u32>),
}

#[derive(Debug)]
pub struct SyncState {
    counters: HashMap<u32, Counter>,
    alarms: HashMap<u32, Alarm>,
    fences: HashMap<u32, Fence>,
    /// Blocked clients
    waits: HashMap<u32, Wait>,
    priorities: HashMap<u32, i32>,
    /// Time of the last input event (IDLETIME origin)
    last_input: Instant,
}

impl Default for SyncState {
    fn default() -> Self {
        let mut counters = HashMap::new();
        for id in [SERVERTIME, IDLETIME] {
            counters.insert(id, Counter { value: 0, owner: 0 });
        }
        SyncState {
            counters,
            alarms: HashMap::new(),
            fences: HashMap::new(),
            waits: HashMap::new(),
            priorities: HashMap::new(),
            last_input: Instant::now(),
        }
    }
}

impl SyncState {
    /// Whether a client is blocked in Await / AwaitFence
    pub fn blocked(&self, client: u32) -> bool {
        self.waits.contains_key(&client)
    }

    fn id_in_use(&self, id: u32) -> bool {
        id == 0
            || self.counters.contains_key(&id)
            || self.alarms.contains_key(&id)
            || self.fences.contains_key(&id)
    }

    /// Whether any trigger waits on `counter`
    fn watched(&self, counter: u32) -> bool {
        self.alarms
            .values()
            .any(|a| a.state == ACTIVE && a.trigger.counter == counter)
            || self.waits.values().any(|w| match w {
                Wait::Counters(c) => c.iter().any(|(t, _)| t.counter == counter),
                Wait::Fences(_) => false,
            })
    }
}

fn now_ms(server: &Server) -> i64 {
    server.start_instant.elapsed().as_millis() as i64
}

/// Advance the system counters (called when backend events are polled)
pub fn tick(server: &mut Server) {
    let servertime = now_ms(server);
    let idle = server.ext.sync.last_input.elapsed().as_millis() as i64;
    set_counter_value(server, SERVERTIME, servertime);
    set_counter_value(server, IDLETIME, idle);
}

/// An input event happened: IDLETIME restarts from 0
pub fn input_happened(server: &mut Server) {
    server.ext.sync.last_input = Instant::now();
    set_counter_value(server, IDLETIME, 0);
}

/// Change a counter's value and run the triggers waiting on it
fn set_counter_value(server: &mut Server, counter: u32, value: i64) {
    let Some(c) = server.ext.sync.counters.get_mut(&counter) else {
        return;
    };
    let old = c.value;
    c.value = value;
    if old != value && server.ext.sync.watched(counter) {
        counter_changed(server, counter, old);
    }
}

fn counter_value(server: &Server, counter: u32) -> Option<i64> {
    server.ext.sync.counters.get(&counter).map(|c| c.value)
}

/// Check the Await and alarm triggers on `counter` after it changed from `old`
fn counter_changed(server: &mut Server, counter: u32, old: i64) {
    let Some(new) = counter_value(server, counter) else {
        return;
    };
    let mut clients: Vec<u32> = server
        .ext
        .sync
        .waits
        .iter()
        .filter(|(_, w)| match w {
            Wait::Counters(c) => c
                .iter()
                .any(|(t, _)| t.counter == counter && t.check(old, new)),
            Wait::Fences(_) => false,
        })
        .map(|(&c, _)| c)
        .collect();
    clients.sort_unstable();
    for client in clients {
        await_fired(server, client, None);
    }
    let mut alarms: Vec<u32> = server
        .ext
        .sync
        .alarms
        .iter()
        .filter(|(_, a)| a.state == ACTIVE && a.trigger.counter == counter)
        .filter(|(_, a)| a.trigger.check(old, new))
        .map(|(&id, _)| id)
        .collect();
    alarms.sort_unstable();
    for alarm in alarms {
        alarm_fired(server, alarm);
    }
}

/// A blocked client's Await is satisfied: send its CounterNotify events and
/// release it. `destroyed` is the counter being destroyed, if that is why.
fn await_fired(server: &mut Server, client: u32, destroyed: Option<u32>) {
    let Some(Wait::Counters(conds)) = server.ext.sync.waits.remove(&client) else {
        return;
    };
    let time = server.server_time();
    let mut events = Vec::new();
    for (t, threshold) in conds {
        if Some(t.counter) == destroyed {
            events.push((t, 0, true));
            continue;
        }
        let Some(value) = counter_value(server, t.counter) else {
            continue;
        };
        let Some(diff) = value.checked_sub(t.test_value) else {
            continue;
        };
        let send = if t.positive() {
            diff >= threshold
        } else {
            diff <= threshold
        };
        if send {
            events.push((t, value, false));
        }
    }
    let n = events.len();
    for (i, (t, value, gone)) in events.into_iter().enumerate() {
        let mut b = Buf::new();
        b.u8(SYNC_EVENT_BASE).u8(0).u16(0).u32(t.counter);
        push_i64(&mut b, t.test_value);
        push_i64(&mut b, value);
        b.u32(time).u16((n - i - 1) as u16).u8(gone as u8);
        queue_to(server, client, b.finish_event());
    }
}

/// An alarm's trigger fired (or its counter went away)
fn alarm_fired(server: &mut Server, id: u32) {
    let counter_now = {
        let Some(a) = server.ext.sync.alarms.get(&id) else {
            return;
        };
        if a.state != ACTIVE {
            return;
        }
        counter_value(server, a.trigger.counter)
    };
    let a = server.ext.sync.alarms.get_mut(&id).unwrap();
    let comparison = matches!(
        a.trigger.test_type,
        POSITIVE_COMPARISON | NEGATIVE_COMPARISON
    );
    if counter_now.is_none() || (a.delta == 0 && comparison) {
        a.state = INACTIVE;
    }
    let old_test = a.trigger.test_value;
    let mut new_test = old_test;
    if let (ACTIVE, Some(value)) = (a.state, counter_now) {
        // Add delta until the trigger is false again
        let mut t = a.trigger;
        loop {
            match t.test_value.checked_add(a.delta) {
                Some(v) => t.test_value = v,
                None => {
                    a.state = INACTIVE;
                    t.test_value = old_test;
                    break;
                }
            }
            if !t.check(value, value) {
                break;
            }
        }
        new_test = t.test_value;
    }
    send_alarm_notify(server, id);
    if let Some(a) = server.ext.sync.alarms.get_mut(&id) {
        a.trigger.test_value = new_test;
    }
}

fn send_alarm_notify(server: &mut Server, id: u32) {
    let Some(a) = server.ext.sync.alarms.get(&id) else {
        return;
    };
    let clients: Vec<u32> = a.clients.iter().copied().collect();
    let value = counter_value(server, a.trigger.counter).unwrap_or(0);
    let (test, state) = (a.trigger.test_value, a.state);
    let time = server.server_time();
    let mut b = Buf::new();
    b.u8(SYNC_EVENT_BASE + 1).u8(0).u16(0).u32(id);
    push_i64(&mut b, value);
    push_i64(&mut b, test);
    b.u32(time).u8(state);
    let ev = b.finish_event();
    for c in clients {
        queue_to(server, c, ev.clone());
    }
}

/// Destroy a counter: blocked clients waiting on it are released with a
/// destroyed CounterNotify, alarms on it lose their counter
fn destroy_counter(server: &mut Server, counter: u32) {
    let mut clients: Vec<u32> = server
        .ext
        .sync
        .waits
        .iter()
        .filter(
            |(_, w)| matches!(w, Wait::Counters(c) if c.iter().any(|(t, _)| t.counter == counter)),
        )
        .map(|(&c, _)| c)
        .collect();
    clients.sort_unstable();
    for client in clients {
        await_fired(server, client, Some(counter));
    }
    server.ext.sync.counters.remove(&counter);
    let mut alarms: Vec<u32> = server
        .ext
        .sync
        .alarms
        .iter()
        .filter(|(_, a)| a.trigger.counter == counter)
        .map(|(&id, _)| id)
        .collect();
    alarms.sort_unstable();
    for id in alarms {
        if let Some(a) = server.ext.sync.alarms.get_mut(&id) {
            a.trigger.counter = 0;
        }
        alarm_fired(server, id);
    }
}

fn destroy_alarm(server: &mut Server, id: u32) {
    if let Some(a) = server.ext.sync.alarms.get_mut(&id) {
        a.state = DESTROYED;
        send_alarm_notify(server, id);
        server.ext.sync.alarms.remove(&id);
    }
}

/// Release clients blocked in AwaitFence on `fence`
fn release_fence_waiters(server: &mut Server, fence: u32) {
    server
        .ext
        .sync
        .waits
        .retain(|_, w| !matches!(w, Wait::Fences(f) if f.contains(&fence)));
}

/// Release everything owned by a disconnected client
pub fn client_gone(server: &mut Server, client: u32) {
    server.ext.sync.waits.remove(&client);
    server.ext.sync.priorities.remove(&client);
    let mut counters: Vec<u32> = owned(&server.ext.sync.counters, client, |c| c.owner);
    counters.sort_unstable();
    for c in counters {
        destroy_counter(server, c);
    }
    let mut alarms: Vec<u32> = owned(&server.ext.sync.alarms, client, |a| a.owner);
    alarms.sort_unstable();
    for a in alarms {
        destroy_alarm(server, a);
    }
    for a in server.ext.sync.alarms.values_mut() {
        a.clients.remove(&client);
    }
    let fences: Vec<u32> = owned(&server.ext.sync.fences, client, |f| f.owner);
    for f in fences {
        server.ext.sync.fences.remove(&f);
        release_fence_waiters(server, f);
    }
}

impl Server {
    /// Whether `id` names a SYNC counter, alarm or fence
    pub(crate) fn sync_id_in_use(&self, id: u32) -> bool {
        id != 0 && self.ext.sync.id_in_use(id)
    }
}

fn owned<T>(map: &HashMap<u32, T>, client: u32, owner: impl Fn(&T) -> u32) -> Vec<u32> {
    map.iter()
        .filter(|(_, v)| owner(v) == client)
        .map(|(&k, _)| k)
        .collect()
}

fn push_i64(b: &mut Buf, v: i64) {
    b.i32((v >> 32) as i32).u32(v as u32);
}

fn r64(d: &[u8], off: usize) -> i64 {
    ((r32(d, off) as i32 as i64) << 32) | r32(d, off + 4) as i64
}

/// Parse a trigger (counter, value type, value, test type) at `off` and
/// compute its test value. Err = (error code, bad value).
fn parse_trigger(server: &Server, d: &[u8], off: usize) -> Result<Trigger, (u8, u32)> {
    let mut t = Trigger {
        counter: r32(d, off),
        value_type: r32(d, off + 4),
        wait_value: r64(d, off + 8),
        test_value: 0,
        test_type: r32(d, off + 16),
    };
    resolve_trigger(server, &mut t)?;
    Ok(t)
}

/// Validate a trigger and compute its absolute test value
fn resolve_trigger(server: &Server, t: &mut Trigger) -> Result<(), (u8, u32)> {
    if t.value_type > RELATIVE {
        return Err((err::BAD_VALUE, t.value_type));
    }
    if t.test_type > NEGATIVE_COMPARISON {
        return Err((err::BAD_VALUE, t.test_type));
    }
    let current = match t.counter {
        0 => None,
        c => Some(counter_value(server, c).ok_or((BAD_COUNTER, c))?),
    };
    t.test_value = match (t.value_type, current) {
        (ABSOLUTE, _) => t.wait_value,
        (_, Some(v)) => v
            .checked_add(t.wait_value)
            .ok_or((err::BAD_VALUE, (t.wait_value >> 32) as u32))?,
        (_, None) => return Err((err::BAD_MATCH, 0)),
    };
    Ok(())
}

/// Apply CreateAlarm/ChangeAlarm attributes. Err = (error code, bad value).
fn change_alarm(
    server: &Server,
    alarm: &mut Alarm,
    client: u32,
    mask: u32,
    values: &[u8],
) -> Result<(), (u8, u32)> {
    if mask & !0x3f != 0 {
        return Err((err::BAD_VALUE, mask));
    }
    let mut off = 0;
    let mut t = alarm.trigger;
    let mut take32 = || {
        let v = r32(values, off);
        off += 4;
        v
    };
    if mask & CA_COUNTER != 0 {
        t.counter = take32();
    }
    if mask & CA_VALUE_TYPE != 0 {
        t.value_type = take32();
    }
    if mask & CA_VALUE != 0 {
        let hi = take32();
        let lo = take32();
        t.wait_value = ((hi as i32 as i64) << 32) | lo as i64;
    }
    if mask & CA_TEST_TYPE != 0 {
        t.test_type = take32();
    }
    let mut delta = alarm.delta;
    if mask & CA_DELTA != 0 {
        let hi = take32();
        let lo = take32();
        delta = ((hi as i32 as i64) << 32) | lo as i64;
    }
    let events = (mask & CA_EVENTS != 0).then(&mut take32);
    if values.len() < off {
        return Err((err::BAD_LENGTH, 0));
    }
    if events.is_some_and(|e| e > 1) {
        return Err((err::BAD_VALUE, events.unwrap()));
    }
    resolve_trigger(server, &mut t)?;
    if (t.positive() && delta < 0) || (!t.positive() && delta > 0) {
        return Err((err::BAD_MATCH, 0));
    }
    alarm.trigger = t;
    alarm.delta = delta;
    match events {
        Some(0) => {
            alarm.clients.remove(&client);
        }
        Some(_) => {
            alarm.clients.insert(client);
        }
        None => {}
    }
    Ok(())
}

/// Handle a SYNC request. Replies/errors are appended to `out`.
pub fn handle(
    server: &mut Server,
    client: u32,
    minor: u8,
    seq: u16,
    data: &[u8],
    out: &mut Vec<u8>,
) {
    let bad = |code: u8, val: u32| error(code, seq, val, minor as u16, SYNC_MAJOR);
    // System counters are current when read or waited on
    if matches!(minor, 5 | 7 | 8 | 9) {
        tick(server);
    }
    match minor {
        0 => {
            // Initialize
            let mut b = Buf::reply(0, seq);
            b.u8(3).u8(1);
            out.extend(b.finish_reply());
        }
        1 => out.extend(encode_list_system_counters(seq)),
        2 => {
            // CreateCounter: id, initial value
            let id = r32(data, 0);
            if server.ext.sync.id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            let value = r64(data, 4);
            server.ext.sync.counters.insert(
                id,
                Counter {
                    value,
                    owner: client,
                },
            );
        }
        3 | 4 => {
            // SetCounter / ChangeCounter: counter, value or amount
            let id = r32(data, 0);
            let Some(c) = server.ext.sync.counters.get(&id) else {
                return out.extend(bad(BAD_COUNTER, id));
            };
            if c.owner == 0 {
                return out.extend(bad(err::BAD_ACCESS, id));
            }
            let arg = r64(data, 4);
            let value = if minor == 3 {
                arg
            } else {
                match c.value.checked_add(arg) {
                    Some(v) => v,
                    None => return out.extend(bad(err::BAD_VALUE, (arg >> 32) as u32)),
                }
            };
            set_counter_value(server, id, value);
        }
        5 => {
            // QueryCounter
            let id = r32(data, 0);
            let Some(value) = counter_value(server, id) else {
                return out.extend(bad(BAD_COUNTER, id));
            };
            let mut b = Buf::reply(0, seq);
            push_i64(&mut b, value);
            out.extend(b.finish_reply());
        }
        6 => {
            // DestroyCounter
            let id = r32(data, 0);
            match server.ext.sync.counters.get(&id) {
                None => out.extend(bad(BAD_COUNTER, id)),
                Some(c) if c.owner == 0 => out.extend(bad(err::BAD_ACCESS, id)),
                Some(_) => destroy_counter(server, id),
            }
        }
        7 => {
            // Await: list of (trigger, event threshold), 28 bytes each
            if data.is_empty() {
                return out.extend(bad(err::BAD_VALUE, 0));
            }
            if !data.len().is_multiple_of(28) {
                return out.extend(bad(err::BAD_LENGTH, 0));
            }
            let mut conds = Vec::new();
            for off in (0..data.len()).step_by(28) {
                if r32(data, off) == 0 {
                    return out.extend(bad(BAD_COUNTER, 0));
                }
                match parse_trigger(server, data, off) {
                    Ok(t) => conds.push((t, r64(data, off + 20))),
                    Err((code, val)) => return out.extend(bad(code, val)),
                }
            }
            server
                .ext
                .sync
                .waits
                .insert(client, Wait::Counters(conds.clone()));
            // Already satisfied (comparisons only: transitions need a change)
            let fired = conds
                .iter()
                .any(|(t, _)| counter_value(server, t.counter).is_some_and(|v| t.check(v, v)));
            if fired {
                await_fired(server, client, None);
            }
        }
        8 => {
            // CreateAlarm: id, value-mask, values
            let id = r32(data, 0);
            if server.ext.sync.id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            let mut alarm = Alarm {
                owner: client,
                trigger: Trigger {
                    counter: 0,
                    value_type: ABSOLUTE,
                    wait_value: 0,
                    test_value: 0,
                    test_type: POSITIVE_COMPARISON,
                },
                delta: 1,
                state: INACTIVE,
                clients: BTreeSet::from([client]),
            };
            if let Err((code, val)) =
                change_alarm(server, &mut alarm, client, r32(data, 4), &data[8..])
            {
                return out.extend(bad(code, val));
            }
            let counter = alarm.trigger.counter;
            if counter != 0 {
                alarm.state = ACTIVE;
            }
            let trigger = alarm.trigger;
            server.ext.sync.alarms.insert(id, alarm);
            // A NULL counter does not trigger in CreateAlarm
            if counter_value(server, counter).is_some_and(|v| trigger.check(v, v)) {
                alarm_fired(server, id);
            }
        }
        9 => {
            // ChangeAlarm: id, value-mask, values
            let id = r32(data, 0);
            let Some(mut alarm) = server.ext.sync.alarms.get(&id).cloned() else {
                return out.extend(bad(BAD_ALARM, id));
            };
            if let Err((code, val)) =
                change_alarm(server, &mut alarm, client, r32(data, 4), &data[8..])
            {
                return out.extend(bad(code, val));
            }
            alarm.state = ACTIVE;
            let trigger = alarm.trigger;
            server.ext.sync.alarms.insert(id, alarm);
            // A NULL counter does trigger in ChangeAlarm
            let fire = match counter_value(server, trigger.counter) {
                None => true,
                Some(v) => trigger.check(v, v),
            };
            if fire {
                alarm_fired(server, id);
            }
        }
        10 => {
            // QueryAlarm
            let id = r32(data, 0);
            let Some(a) = server.ext.sync.alarms.get(&id) else {
                return out.extend(bad(BAD_ALARM, id));
            };
            let t = a.trigger;
            let mut b = Buf::reply(0, seq);
            b.u32(t.counter).u32(t.value_type);
            push_i64(&mut b, t.wait_value);
            b.u32(t.test_type);
            push_i64(&mut b, a.delta);
            b.u8(a.clients.contains(&client) as u8).u8(a.state).u16(0);
            out.extend(b.finish_reply());
        }
        11 => {
            // DestroyAlarm
            let id = r32(data, 0);
            if !server.ext.sync.alarms.contains_key(&id) {
                return out.extend(bad(BAD_ALARM, id));
            }
            destroy_alarm(server, id);
        }
        12 | 13 => {
            // SetPriority (id, priority) / GetPriority (id): id None = self
            let id = r32(data, 0);
            let target = if id == 0 {
                Some(client)
            } else {
                server.resource_owner(id)
            };
            let Some(target) = target else {
                return out.extend(bad(err::BAD_MATCH, id));
            };
            if minor == 12 {
                server
                    .ext
                    .sync
                    .priorities
                    .insert(target, r32(data, 4) as i32);
            } else {
                let p = server.ext.sync.priorities.get(&target).copied();
                let mut b = Buf::reply(0, seq);
                b.i32(p.unwrap_or(0));
                out.extend(b.finish_reply());
            }
        }
        14 => {
            // CreateFence: drawable, fence, initially-triggered
            let (drawable, id) = (r32(data, 0), r32(data, 4));
            if super::drawable_geometry(server, drawable).is_none() {
                return out.extend(bad(err::BAD_DRAWABLE, drawable));
            }
            if server.ext.sync.id_in_use(id) {
                return out.extend(bad(err::BAD_ID_CHOICE, id));
            }
            server.ext.sync.fences.insert(
                id,
                Fence {
                    owner: client,
                    triggered: r8(data, 8) != 0,
                },
            );
        }
        15..=18 => {
            let id = r32(data, 0);
            let Some(f) = server.ext.sync.fences.get_mut(&id) else {
                return out.extend(bad(BAD_FENCE, id));
            };
            match minor {
                15 => {
                    // TriggerFence: rendering is synchronous, so at once
                    f.triggered = true;
                    release_fence_waiters(server, id);
                }
                16 => {
                    // ResetFence
                    if !f.triggered {
                        return out.extend(bad(err::BAD_MATCH, id));
                    }
                    f.triggered = false;
                }
                17 => {
                    // DestroyFence
                    server.ext.sync.fences.remove(&id);
                    release_fence_waiters(server, id);
                }
                _ => {
                    // QueryFence
                    let mut b = Buf::reply(0, seq);
                    b.u8(f.triggered as u8);
                    out.extend(b.finish_reply());
                }
            }
        }
        19 => {
            // AwaitFence: list of fences
            let fences: Vec<u32> = data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            let mut any = false;
            for &f in &fences {
                match server.ext.sync.fences.get(&f) {
                    None => return out.extend(bad(BAD_FENCE, f)),
                    Some(fence) => any |= fence.triggered,
                }
            }
            if !any && !fences.is_empty() {
                server.ext.sync.waits.insert(client, Wait::Fences(fences));
            }
        }
        _ => out.extend(bad(err::BAD_REQUEST, 0)),
    }
}

/// ListSystemCounters reply: SERVERTIME and IDLETIME (resolution 1 ms).
/// Each entry is counter(4), resolution(8), name length(2), name, padded.
fn encode_list_system_counters(seq: u16) -> Vec<u8> {
    let mut b = Buf::reply(0, seq);
    b.u32(2).zeros(20);
    for (id, name) in [(SERVERTIME, "SERVERTIME"), (IDLETIME, "IDLETIME")] {
        let start = b.len();
        b.u32(id);
        push_i64(&mut b, 1);
        b.u16(name.len() as u16).bytes(name.as_bytes());
        let len = b.len() - start;
        b.zeros(super::wire::pad4(len) - len);
    }
    b.finish_reply()
}
