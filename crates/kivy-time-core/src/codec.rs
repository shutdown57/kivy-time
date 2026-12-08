//! Little-endian binary encoding for ops (WAL), snapshot records, and the
//! wire protocol (`kivy-time-proto` reuses it). Part of the on-disk format: change
//! it only together with `FORMAT_VERSION`.

use std::sync::Arc;

use imbl::OrdMap;
use serde_json::value::RawValue;

use crate::entry::{Check, Cond, Entries, Entry, EntryState, Key, KeyEntry, Mode, Op, Repeat};
use crate::events::{EvPos, Event, EventId, Filter};
use crate::schedule::{CatchUp, Limits, ScheduleSpec};
use crate::subs::{Deliver, DlqAction, SubConfig, SubState};
use crate::time::Nanos;
use crate::value::Value;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("decode error at byte {pos}: {what}")]
pub struct DecodeError {
    pub pos: usize,
    pub what: &'static str,
}

pub(crate) mod tag {
    pub const SET: u8 = 1;
    pub const APPEND: u8 = 2;
    pub const DEL: u8 = 3;
    pub const DEL_ENTRY: u8 = 4;
    pub const TXN: u8 = 5;
    pub const SWEEP: u8 = 6;
    pub const REPEAT: u8 = 7;
    pub const FIRE: u8 = 8;
    pub const SUB_CREATE: u8 = 9;
    pub const SUB_DELETE: u8 = 10;
    pub const SUB_ACK: u8 = 11;
    pub const SUB_DLQ: u8 = 12;
    pub const DEFER: u8 = 13;
    pub const LOAD: u8 = 14;
}

// ---------- encoding ----------

pub fn put_u8(b: &mut Vec<u8>, v: u8) {
    b.push(v);
}
pub fn put_u16(b: &mut Vec<u8>, v: u16) {
    b.extend_from_slice(&v.to_le_bytes());
}
pub fn put_u32(b: &mut Vec<u8>, v: u32) {
    b.extend_from_slice(&v.to_le_bytes());
}
pub fn put_u64(b: &mut Vec<u8>, v: u64) {
    b.extend_from_slice(&v.to_le_bytes());
}
pub fn put_i64(b: &mut Vec<u8>, v: i64) {
    b.extend_from_slice(&v.to_le_bytes());
}

/// Lengths are u32; inputs are bounded by `Limits` long before 4 GiB.
pub fn put_bytes(b: &mut Vec<u8>, v: &[u8]) {
    put_u32(b, u32::try_from(v.len()).expect("field under 4 GiB"));
    b.extend_from_slice(v);
}

pub fn put_opt_u64(b: &mut Vec<u8>, v: Option<u64>) {
    match v {
        None => put_u8(b, 0),
        Some(x) => {
            put_u8(b, 1);
            put_u64(b, x);
        }
    }
}

pub fn put_opt_i64(b: &mut Vec<u8>, v: Option<i64>) {
    put_opt_u64(b, v.map(i64::cast_unsigned));
}

pub fn put_value(b: &mut Vec<u8>, v: &Value) {
    match v {
        Value::None => put_u8(b, 0),
        Value::Str(s) => {
            put_u8(b, 1);
            put_bytes(b, s.as_bytes());
        }
        Value::Int(i) => {
            put_u8(b, 2);
            put_i64(b, *i);
        }
        Value::Float(f) => {
            put_u8(b, 3);
            put_u64(b, f.to_bits());
        }
        Value::Bool(x) => {
            put_u8(b, 4);
            put_u8(b, u8::from(*x));
        }
        Value::Json(j) => {
            put_u8(b, 5);
            put_bytes(b, j.get().as_bytes());
        }
        Value::Bytes(x) => {
            put_u8(b, 6);
            put_bytes(b, x);
        }
        Value::Ref(r) => {
            put_u8(b, 7);
            put_u64(b, r.loc.seg);
            put_u64(b, r.loc.off);
            put_u32(b, r.loc.len);
            put_u32(b, r.loc.crc);
            put_u8(b, r.loc.kind);
        }
    }
}

pub fn put_mode(b: &mut Vec<u8>, m: Mode) {
    match m {
        Mode::Single => put_u8(b, 1),
        Mode::History {
            max_entries,
            max_age_ns,
        } => {
            put_u8(b, 2);
            put_opt_u64(b, max_entries);
            put_opt_i64(b, max_age_ns);
        }
    }
}

/// The op's tag (stored in the frame header).
pub fn op_tag(op: &Op) -> u8 {
    match op {
        Op::Set { .. } => tag::SET,
        Op::Append { .. } => tag::APPEND,
        Op::Del { .. } => tag::DEL,
        Op::DelEntry { .. } => tag::DEL_ENTRY,
        Op::Txn { .. } => tag::TXN,
        Op::RetentionSweep => tag::SWEEP,
        Op::Repeat { .. } => tag::REPEAT,
        Op::Fire { .. } => tag::FIRE,
        Op::SubCreate { .. } => tag::SUB_CREATE,
        Op::SubDelete { .. } => tag::SUB_DELETE,
        Op::SubAck { .. } => tag::SUB_ACK,
        Op::SubDlq { .. } => tag::SUB_DLQ,
        Op::Defer { .. } => tag::DEFER,
        Op::Load { .. } => tag::LOAD,
    }
}

/// Encodes the op body (without its tag).
pub fn put_op_body(b: &mut Vec<u8>, op: &Op) {
    match op {
        Op::Set {
            key,
            time,
            value,
            fire,
            mode,
        } => {
            put_bytes(b, key.as_bytes());
            put_i64(b, time.0);
            put_value(b, value);
            put_u8(b, u8::from(*fire));
            match mode {
                None => put_u8(b, 0),
                Some(m) => put_mode(b, *m),
            }
        }
        Op::Append {
            key,
            time,
            value,
            fire,
        } => {
            put_bytes(b, key.as_bytes());
            put_i64(b, time.0);
            put_value(b, value);
            put_u8(b, u8::from(*fire));
        }
        Op::Del { key } => put_bytes(b, key.as_bytes()),
        Op::DelEntry { key, time, seq } => {
            put_bytes(b, key.as_bytes());
            put_i64(b, time.0);
            put_u32(b, *seq);
        }
        Op::Txn { conds, ops } => {
            put_u32(b, u32::try_from(conds.len()).expect("txn size is limited"));
            for c in conds {
                put_bytes(b, c.key.as_bytes());
                match &c.check {
                    Check::ModRev(r) => {
                        put_u8(b, 1);
                        put_u64(b, *r);
                    }
                    Check::Value(v) => {
                        put_u8(b, 2);
                        put_value(b, v);
                    }
                }
            }
            put_u32(b, u32::try_from(ops.len()).expect("txn size is limited"));
            for o in ops {
                put_u8(b, op_tag(o));
                put_op_body(b, o);
            }
        }
        Op::RetentionSweep => {}
        Op::Repeat {
            key,
            value,
            mode,
            spec,
            limits,
            catch_up,
            start,
        } => {
            put_bytes(b, key.as_bytes());
            put_value(b, value);
            match mode {
                None => put_u8(b, 0),
                Some(m) => put_mode(b, *m),
            }
            put_spec(b, spec, *limits, *catch_up);
            put_opt_i64(b, start.map(|n| n.0));
        }
        Op::Fire {
            items,
            catch_up,
            at,
        } => {
            put_i64(b, at.0);
            put_u8(b, catch_up.map_or(0, catch_up_tag));
            put_u32(
                b,
                u32::try_from(items.len()).expect("fire batch under 4G items"),
            );
            for (k, t, seq) in items {
                put_bytes(b, k.as_bytes());
                put_i64(b, t.0);
                put_u32(b, *seq);
            }
        }
        Op::SubCreate { name, cfg } => {
            put_bytes(b, name.as_bytes());
            put_sub_config(b, cfg);
        }
        Op::SubDelete { name } => put_bytes(b, name.as_bytes()),
        Op::Defer { key, to } => {
            put_bytes(b, key.as_bytes());
            put_i64(b, to.0);
        }
        Op::Load { key, ke } => put_key_entry(b, key, ke),
        Op::SubAck { name, ids } => {
            put_bytes(b, name.as_bytes());
            put_positions(b, ids.iter().copied());
        }
        Op::SubDlq { name, ids, action } => {
            put_bytes(b, name.as_bytes());
            put_positions(b, ids.iter().copied());
            put_u8(
                b,
                match action {
                    DlqAction::Add => 0,
                    DlqAction::Replay => 1,
                    DlqAction::Purge => 2,
                },
            );
        }
    }
}

pub fn len32(n: usize) -> u32 {
    u32::try_from(n).expect("fewer than 4G items")
}

pub fn put_positions(b: &mut Vec<u8>, ps: impl ExactSizeIterator<Item = EvPos>) {
    put_u32(b, len32(ps.len()));
    for (r, i) in ps {
        put_u64(b, r);
        put_u32(b, i);
    }
}

pub fn dur_ns(d: std::time::Duration) -> u64 {
    u64::try_from(d.as_nanos()).unwrap_or(u64::MAX)
}

pub fn put_sub_config(b: &mut Vec<u8>, c: &SubConfig) {
    match &c.filter {
        Filter::Key(k) => {
            put_u8(b, 0);
            put_bytes(b, k.as_bytes());
        }
        Filter::Prefix(p) => {
            put_u8(b, 1);
            put_bytes(b, p.as_bytes());
        }
    }
    put_u64(b, dur_ns(c.ack_wait));
    put_u32(b, c.max_inflight);
    put_u32(b, c.max_deliveries);
    put_u32(b, len32(c.backoff.len()));
    for d in &c.backoff {
        put_u64(b, dur_ns(*d));
    }
    put_u8(b, u8::from(c.ordered_per_key));
    match c.deliver {
        Deliver::All => put_u8(b, 0),
        Deliver::New => put_u8(b, 1),
        Deliver::From(t) => {
            put_u8(b, 2);
            put_i64(b, t.0);
        }
    }
}

/// An event without its shard (the file's) and delivery count.
pub fn put_event(b: &mut Vec<u8>, e: &Event) {
    put_u64(b, e.id.rev);
    put_u32(b, e.id.idx);
    put_bytes(b, e.key.as_bytes());
    put_u32(b, e.seq);
    put_i64(b, e.time.0);
    put_value(b, &e.value);
    put_i64(b, e.fired_at.0);
    put_i64(b, e.late_by_ns);
    put_u64(b, e.missed);
}

pub fn put_sub_state(b: &mut Vec<u8>, name: &str, st: &SubState) {
    put_bytes(b, name.as_bytes());
    put_sub_config(b, &st.cfg);
    put_u64(b, st.floor.0);
    put_u32(b, st.floor.1);
    put_positions(b, st.acked.iter().copied());
    for m in [&st.dlq, &st.retry] {
        put_u32(b, len32(m.len()));
        for e in m.values() {
            put_event(b, e);
        }
    }
}

pub fn catch_up_tag(c: CatchUp) -> u8 {
    match c {
        CatchUp::One => 1,
        CatchUp::All => 2,
        CatchUp::Skip => 3,
    }
}

pub fn put_spec(b: &mut Vec<u8>, spec: &ScheduleSpec, limits: Limits, catch_up: CatchUp) {
    put_bytes(b, spec.text().as_bytes());
    put_bytes(b, spec.tz().as_bytes());
    put_opt_i64(b, limits.until.map(|n| n.0));
    put_opt_u64(b, limits.count);
    put_u8(b, catch_up_tag(catch_up));
}

pub fn put_key_entry(b: &mut Vec<u8>, key: &str, ke: &KeyEntry) {
    put_bytes(b, key.as_bytes());
    put_u64(b, ke.id);
    put_mode(b, ke.mode);
    put_u32(b, ke.next_seq);
    put_u64(b, ke.create_rev);
    put_u64(b, ke.mod_rev);
    put_u64(b, ke.version);
    put_i64(b, ke.created.0);
    put_i64(b, ke.updated.0);
    put_u32(
        b,
        u32::try_from(ke.len()).expect("entries per key fit u32 (seq is u32)"),
    );
    for e in ke.iter() {
        put_i64(b, e.time.0);
        put_u32(b, e.seq);
        put_u8(
            b,
            match e.state {
                EntryState::Pending => 0,
                EntryState::Fired => 1,
                EntryState::Silent => 2,
            },
        );
        put_value(b, &e.value);
    }
    match &ke.sched {
        None => put_u8(b, 0),
        Some(r) => {
            put_u8(b, 1);
            put_spec(b, &r.spec, r.limits, r.catch_up);
            put_i64(b, r.anchor.0);
            put_u64(b, r.fired);
            put_value(b, &r.template);
            put_i64(b, r.next.0.0);
            put_u32(b, r.next.1);
        }
    }
}

// ---------- decoding ----------

pub struct Dec<'a> {
    buf: &'a [u8],
    pos: usize,
    vlog: Option<Arc<crate::vlog::Vlog>>,
}

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self {
            buf,
            pos: 0,
            vlog: None,
        }
    }

    /// Value-log pointers (snapshot files) need the shard's log.
    #[must_use]
    pub(crate) fn with_vlog(mut self, vlog: Option<Arc<crate::vlog::Vlog>>) -> Self {
        self.vlog = vlog;
        self
    }

    pub fn err<T>(&self, what: &'static str) -> Result<T, DecodeError> {
        Err(DecodeError {
            pos: self.pos,
            what,
        })
    }

    pub fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if self.buf.len() - self.pos < n {
            return self.err("truncated");
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    pub fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }
    pub fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }
    pub fn i64(&mut self) -> Result<i64, DecodeError> {
        Ok(i64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }

    pub fn bool(&mut self) -> Result<bool, DecodeError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => self.err("bad bool"),
        }
    }

    pub fn bytes(&mut self) -> Result<&'a [u8], DecodeError> {
        let n = self.u32()? as usize;
        self.take(n)
    }

    pub fn str(&mut self) -> Result<&'a str, DecodeError> {
        let b = self.bytes()?;
        std::str::from_utf8(b).or_else(|_| self.err("invalid UTF-8"))
    }

    pub fn key(&mut self) -> Result<Key, DecodeError> {
        Ok(Arc::from(self.str()?))
    }

    pub fn opt_u64(&mut self) -> Result<Option<u64>, DecodeError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u64()?)),
            _ => self.err("bad option tag"),
        }
    }

    pub fn opt_i64(&mut self) -> Result<Option<i64>, DecodeError> {
        Ok(self.opt_u64()?.map(u64::cast_signed))
    }

    pub fn value(&mut self) -> Result<Value, DecodeError> {
        Ok(match self.u8()? {
            0 => Value::None,
            1 => Value::Str(Arc::from(self.str()?)),
            2 => Value::Int(self.i64()?),
            3 => {
                let f = f64::from_bits(self.u64()?);
                if !f.is_finite() {
                    return self.err("non-finite float");
                }
                Value::Float(f)
            }
            4 => Value::Bool(self.bool()?),
            5 => {
                let s = self.str()?;
                let raw =
                    RawValue::from_string(s.to_owned()).or_else(|_| self.err("invalid JSON"))?;
                Value::Json(Arc::from(raw))
            }
            6 => Value::Bytes(Arc::from(self.bytes()?)),
            7 => {
                let loc = crate::vlog::Loc {
                    seg: self.u64()?,
                    off: self.u64()?,
                    len: self.u32()?,
                    crc: self.u32()?,
                    kind: self.u8()?,
                };
                let Some(vlog) = self.vlog.clone() else {
                    return self.err("value-log pointer without a value log");
                };
                Value::Ref(Arc::new(crate::vlog::VRef { vlog, loc }))
            }
            _ => return self.err("bad value tag"),
        })
    }

    pub fn positions(&mut self) -> Result<Vec<EvPos>, DecodeError> {
        let n = self.u32()? as usize;
        let mut v = Vec::with_capacity(n.min(1 << 16));
        for _ in 0..n {
            v.push((self.u64()?, self.u32()?));
        }
        Ok(v)
    }

    pub fn duration(&mut self) -> Result<std::time::Duration, DecodeError> {
        Ok(std::time::Duration::from_nanos(self.u64()?))
    }

    pub fn sub_config(&mut self) -> Result<SubConfig, DecodeError> {
        let filter = match self.u8()? {
            0 => Filter::Key(self.key()?),
            1 => Filter::Prefix(self.str()?.into()),
            _ => return self.err("bad filter tag"),
        };
        let ack_wait = self.duration()?;
        let (max_inflight, max_deliveries) = (self.u32()?, self.u32()?);
        let n = self.u32()? as usize;
        let backoff = (0..n).map(|_| self.duration()).collect::<Result<_, _>>()?;
        let ordered_per_key = self.bool()?;
        let deliver = match self.u8()? {
            0 => Deliver::All,
            1 => Deliver::New,
            2 => Deliver::From(Nanos(self.i64()?)),
            _ => return self.err("bad deliver tag"),
        };
        Ok(SubConfig {
            filter,
            ack_wait,
            max_inflight,
            max_deliveries,
            backoff,
            ordered_per_key,
            deliver,
        })
    }

    pub fn event(&mut self, shard: u16) -> Result<Event, DecodeError> {
        Ok(Event {
            id: EventId {
                shard,
                rev: self.u64()?,
                idx: self.u32()?,
            },
            key: self.key()?,
            seq: self.u32()?,
            time: Nanos(self.i64()?),
            value: self.value()?,
            fired_at: Nanos(self.i64()?),
            late_by_ns: self.i64()?,
            missed: self.u64()?,
            delivery_count: 1,
        })
    }

    pub fn sub_state(&mut self, shard: u16) -> Result<(Key, SubState), DecodeError> {
        let name = self.key()?;
        let cfg = self.sub_config()?;
        let floor = (self.u64()?, self.u32()?);
        let acked = self.positions()?.into_iter().collect();
        let mut maps = [imbl::OrdMap::new(), imbl::OrdMap::new()];
        for m in &mut maps {
            for _ in 0..self.u32()? {
                let e = self.event(shard)?;
                m.insert(e.pos(), Arc::new(e));
            }
        }
        let [dlq, retry] = maps;
        Ok((
            name,
            SubState {
                cfg,
                floor,
                acked,
                dlq,
                retry,
            },
        ))
    }

    pub fn mode_tag(&mut self, t: u8) -> Result<Mode, DecodeError> {
        match t {
            1 => Ok(Mode::Single),
            2 => Ok(Mode::History {
                max_entries: self.opt_u64()?,
                max_age_ns: self.opt_i64()?,
            }),
            _ => self.err("bad mode tag"),
        }
    }

    pub fn op_body(&mut self, t: u8) -> Result<Op, DecodeError> {
        Ok(match t {
            tag::SET => {
                let key = self.key()?;
                let time = Nanos(self.i64()?);
                let value = self.value()?;
                let fire = self.bool()?;
                let mode = match self.u8()? {
                    0 => None,
                    m => Some(self.mode_tag(m)?),
                };
                Op::Set {
                    key,
                    time,
                    value,
                    fire,
                    mode,
                }
            }
            tag::APPEND => Op::Append {
                key: self.key()?,
                time: Nanos(self.i64()?),
                value: self.value()?,
                fire: self.bool()?,
            },
            tag::DEL => Op::Del { key: self.key()? },
            tag::DEL_ENTRY => Op::DelEntry {
                key: self.key()?,
                time: Nanos(self.i64()?),
                seq: self.u32()?,
            },
            tag::TXN => {
                let n = self.u32()? as usize;
                let mut conds = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let key = self.key()?;
                    let check = match self.u8()? {
                        1 => Check::ModRev(self.u64()?),
                        2 => Check::Value(self.value()?),
                        _ => return self.err("bad check tag"),
                    };
                    conds.push(Cond { key, check });
                }
                let n = self.u32()? as usize;
                let mut ops = Vec::with_capacity(n.min(1024));
                for _ in 0..n {
                    let t = self.u8()?;
                    if matches!(t, tag::TXN | tag::SWEEP | tag::FIRE) {
                        return self.err("nested txn/sweep");
                    }
                    ops.push(self.op_body(t)?);
                }
                Op::Txn { conds, ops }
            }
            tag::SWEEP => Op::RetentionSweep,
            tag::REPEAT => {
                let key = self.key()?;
                let value = self.value()?;
                let mode = match self.u8()? {
                    0 => None,
                    m => Some(self.mode_tag(m)?),
                };
                let (spec, limits, catch_up) = self.spec()?;
                let start = self.opt_i64()?.map(Nanos);
                Op::Repeat {
                    key,
                    value,
                    mode,
                    spec,
                    limits,
                    catch_up,
                    start,
                }
            }
            tag::FIRE => {
                let at = Nanos(self.i64()?);
                let catch_up = match self.u8()? {
                    0 => None,
                    t => Some(self.catch_up(t)?),
                };
                let n = self.u32()? as usize;
                let mut items = Vec::with_capacity(n.min(1 << 16));
                for _ in 0..n {
                    items.push((self.key()?, Nanos(self.i64()?), self.u32()?));
                }
                Op::Fire {
                    items,
                    catch_up,
                    at,
                }
            }
            tag::SUB_CREATE => Op::SubCreate {
                name: self.key()?,
                cfg: self.sub_config()?,
            },
            tag::SUB_DELETE => Op::SubDelete { name: self.key()? },
            tag::DEFER => Op::Defer {
                key: self.key()?,
                to: Nanos(self.i64()?),
            },
            tag::LOAD => {
                let (key, ke) = self.key_entry()?;
                Op::Load {
                    key,
                    ke: Box::new(ke),
                }
            }
            tag::SUB_ACK => Op::SubAck {
                name: self.key()?,
                ids: self.positions()?,
            },
            tag::SUB_DLQ => {
                let (name, ids) = (self.key()?, self.positions()?);
                let action = match self.u8()? {
                    0 => DlqAction::Add,
                    1 => DlqAction::Replay,
                    2 => DlqAction::Purge,
                    _ => return self.err("bad DLQ action"),
                };
                Op::SubDlq { name, ids, action }
            }
            _ => return self.err("bad op tag"),
        })
    }

    pub fn catch_up(&self, t: u8) -> Result<CatchUp, DecodeError> {
        match t {
            1 => Ok(CatchUp::One),
            2 => Ok(CatchUp::All),
            3 => Ok(CatchUp::Skip),
            _ => self.err("bad catch-up tag"),
        }
    }

    pub fn spec(&mut self) -> Result<(ScheduleSpec, Limits, CatchUp), DecodeError> {
        let text = self.str()?;
        let tz = self.str()?;
        let spec = ScheduleSpec::parse(text, tz).or_else(|_| self.err("bad schedule"))?;
        let limits = Limits {
            until: self.opt_i64()?.map(Nanos),
            count: self.opt_u64()?,
        };
        let t = self.u8()?;
        Ok((spec, limits, self.catch_up(t)?))
    }

    pub fn key_entry(&mut self) -> Result<(Key, KeyEntry), DecodeError> {
        let key = self.key()?;
        let id = self.u64()?;
        let mt = self.u8()?;
        let mode = self.mode_tag(mt)?;
        let next_seq = self.u32()?;
        let (create_rev, mod_rev, version) = (self.u64()?, self.u64()?, self.u64()?);
        let (created, updated) = (Nanos(self.i64()?), Nanos(self.i64()?));
        let n = self.u32()?;
        if n == 0 {
            return self.err("key with no entries");
        }
        let mut list = Vec::with_capacity(n.min(1 << 16) as usize);
        for _ in 0..n {
            let time = Nanos(self.i64()?);
            let seq = self.u32()?;
            let state = match self.u8()? {
                0 => EntryState::Pending,
                1 => EntryState::Fired,
                2 => EntryState::Silent,
                _ => return self.err("bad entry state"),
            };
            list.push(Entry {
                time,
                seq,
                value: self.value()?,
                state,
            });
        }
        let entries = match mode {
            Mode::Single if n == 1 => Entries::Single(list.pop().expect("n == 1")),
            Mode::Single => return self.err("single key with several entries"),
            Mode::History { .. } => Entries::History(
                list.into_iter()
                    .map(|e| ((e.time, e.seq), e))
                    .collect::<OrdMap<_, _>>(),
            ),
        };
        let sched = match self.u8()? {
            0 => None,
            1 => {
                let (spec, limits, catch_up) = self.spec()?;
                let (anchor, fired) = (Nanos(self.i64()?), self.u64()?);
                let template = self.value()?;
                let next = (Nanos(self.i64()?), self.u32()?);
                Some(Arc::new(Repeat {
                    spec,
                    limits,
                    catch_up,
                    anchor,
                    fired,
                    template,
                    next,
                }))
            }
            _ => return self.err("bad schedule flag"),
        };
        Ok((
            key,
            KeyEntry {
                id,
                mode,
                entries,
                next_seq,
                create_rev,
                mod_rev,
                version,
                created,
                updated,
                sched,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roundtrip(op: &Op) -> Op {
        let mut b = Vec::new();
        put_op_body(&mut b, op);
        let mut d = Dec::new(&b);
        let got = d.op_body(op_tag(op)).unwrap();
        assert!(d.is_empty());
        got
    }

    #[test]
    fn ops_roundtrip() {
        let k: Key = Arc::from("k");
        let ops = [
            Op::Set {
                key: k.clone(),
                time: Nanos(-5),
                value: Value::json(r#"{"a":[1,2]}"#).unwrap(),
                fire: true,
                mode: Some(Mode::History {
                    max_entries: Some(3),
                    max_age_ns: Some(-1),
                }),
            },
            Op::Append {
                key: k.clone(),
                time: Nanos(1),
                value: Value::Bytes(Arc::from(&b"\0\xff"[..])),
                fire: false,
            },
            Op::Del { key: k.clone() },
            Op::DelEntry {
                key: k.clone(),
                time: Nanos(i64::MIN),
                seq: u32::MAX,
            },
            Op::Txn {
                conds: vec![
                    Cond {
                        key: k.clone(),
                        check: Check::ModRev(7),
                    },
                    Cond {
                        key: k.clone(),
                        check: Check::Value(Value::Float(1.5)),
                    },
                ],
                ops: vec![Op::Set {
                    key: k,
                    time: Nanos(0),
                    value: Value::Bool(true),
                    fire: false,
                    mode: None,
                }],
            },
            Op::RetentionSweep,
            Op::Repeat {
                key: Arc::from("r"),
                value: Value::Int(1),
                mode: Some(Mode::HISTORY),
                spec: ScheduleSpec::parse("*/5 * * * *", "Europe/Berlin").unwrap(),
                limits: Limits {
                    until: Some(Nanos(9)),
                    count: Some(3),
                },
                catch_up: CatchUp::All,
                start: Some(Nanos(-1)),
            },
            Op::Fire {
                items: vec![(Arc::from("a"), Nanos(5), 2)],
                catch_up: Some(CatchUp::Skip),
                at: Nanos(6),
            },
            Op::Fire {
                items: vec![],
                catch_up: None,
                at: Nanos(-6),
            },
            Op::SubCreate {
                name: Arc::from("s"),
                cfg: SubConfig {
                    filter: Filter::Key(Arc::from("k")),
                    deliver: Deliver::From(Nanos(-3)),
                    ordered_per_key: true,
                    ..SubConfig::default()
                },
            },
            Op::SubCreate {
                name: Arc::from("t"),
                cfg: SubConfig::default(),
            },
            Op::SubDelete {
                name: Arc::from("s"),
            },
            Op::Defer {
                key: Arc::from("d"),
                to: Nanos(-9),
            },
            Op::SubAck {
                name: Arc::from("s"),
                ids: vec![(1, 2), (u64::MAX, 0)],
            },
            Op::SubDlq {
                name: Arc::from("s"),
                ids: vec![(3, 4)],
                action: DlqAction::Purge,
            },
        ];
        for op in &ops {
            assert_eq!(&roundtrip(op), op);
        }
    }

    #[test]
    fn truncated_input_is_an_error_not_a_panic() {
        let mut b = Vec::new();
        put_op_body(
            &mut b,
            &Op::Set {
                key: Arc::from("key"),
                time: Nanos(1),
                value: Value::str("v"),
                fire: false,
                mode: None,
            },
        );
        for cut in 0..b.len() {
            assert!(
                Dec::new(&b[..cut]).op_body(tag::SET).is_err(),
                "cut at {cut}"
            );
        }
    }
}
