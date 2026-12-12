//! Register behaviors (C++ `include/regfw/behaviors.hpp`, `src/runtime/behaviors.cpp`).
//!
//! Every built-in behavior is an inline match on [`Access`]; no closure or
//! allocation is involved. Only custom behaviors own user code.

use crate::types::{Error, RegData, WideRegData, MAX_WORDS};

/// Access behavior of a register or field.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub enum Access {
    #[default]
    Rw,
    Ro,
    W1c,
    W1s,
    W0c,
    W0s,
    Rc,
    WriteOnly,
    /// Storage keeps its value; `on_write` observes the pulse in `raw_data`.
    W1Pulse,
    Rwsc,
    RwscImmediate,
}

#[allow(non_upper_case_globals)]
impl Access {
    pub const rw: Self = Self::Rw;
    pub const ro: Self = Self::Ro;
    pub const wc: Self = Self::W1c;
    pub const int_wc: Self = Self::W1c;
    pub const w1c: Self = Self::W1c;
    pub const w1s: Self = Self::W1s;
    pub const w0c: Self = Self::W0c;
    pub const w0s: Self = Self::W0s;
    pub const rc: Self = Self::Rc;
    pub const write_only: Self = Self::WriteOnly;
    pub const w1_pulse: Self = Self::W1Pulse;
    pub const rwsc: Self = Self::Rwsc;
    pub const rwsc_immediate: Self = Self::RwscImmediate;
    pub const normal_read: Self = Self::Rw;
    pub const cnt_cyc: Self = Self::Ro;

    /// A built-in write leaves storage unchanged; only `on_write` observes it.
    #[inline(always)]
    pub const fn write_is_ignored(self) -> bool {
        matches!(self, Self::Ro | Self::Rc | Self::W1Pulse)
    }
}

/// New storage after writing `value` through `mask`.
#[inline(always)]
pub fn apply_scalar_write(access: Access, current: RegData, value: RegData, mask: RegData) -> RegData {
    match access {
        Access::Rw | Access::WriteOnly | Access::Rwsc => (current & !mask) | (value & mask),
        Access::W1c => current & !(value & mask),
        Access::W1s => current | (value & mask),
        Access::W0c => current & (value | !mask),
        Access::W0s => current | (!value & mask),
        Access::RwscImmediate => current & !mask,
        _ => current,
    }
}

/// Value read through `mask`; a clear-on-read access also clears `stored`.
#[inline(always)]
pub fn apply_scalar_read(access: Access, stored: &mut RegData, mask: RegData) -> RegData {
    if access == Access::WriteOnly {
        return 0;
    }
    let value = *stored & mask;
    if access == Access::Rc {
        *stored &= !mask;
    }
    value
}

/// `out` = new storage after writing `value` through `mask`. Only the first
/// `words` limbs carry value.
#[inline(always)]
pub fn apply_wide_write(
    access: Access,
    out: &mut WideRegData,
    current: &WideRegData,
    value: &WideRegData,
    mask: &WideRegData,
    words: usize,
) {
    for i in 0..words {
        out.set_word(
            i,
            apply_scalar_write(access, current.word(i), value.word(i), mask.word(i)),
        );
    }
    clear_tail(out, words);
}

/// `out` = value read through `mask`; a clear-on-read access also clears `stored`.
#[inline(always)]
pub fn apply_wide_read(
    access: Access,
    stored: &mut WideRegData,
    mask: &WideRegData,
    words: usize,
    out: &mut WideRegData,
) {
    if access == Access::WriteOnly {
        *out = WideRegData::ZERO;
        return;
    }
    for i in 0..words {
        out.set_word(i, apply_scalar_read(access, &mut stored.0[i], mask.word(i)));
    }
    clear_tail(out, words);
}

#[inline(always)]
fn clear_tail(out: &mut WideRegData, words: usize) {
    for word in &mut out.0[words..MAX_WORDS] {
        *word = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessRule {
    pub mask: RegData,
    pub behavior: Access,
}

pub const fn rule(mask: RegData, behavior: Access) -> AccessRule {
    AccessRule { mask, behavior }
}

#[derive(Clone, Copy, Debug)]
pub struct WideAccessRule {
    pub mask: &'static [u64],
    pub behavior: Access,
}

pub const fn wide_rule(mask: &'static [u64], behavior: Access) -> WideAccessRule {
    WideAccessRule { mask, behavior }
}

pub(crate) fn validate_wide_mixed(rules: &[WideAccessRule]) -> Result<(), Error> {
    for (index, rule) in rules.iter().enumerate() {
        for other in &rules[..index] {
            if rule.mask.iter().zip(other.mask).any(|(a, b)| a & b != 0) {
                return Err(Error::configuration("overlapping wide mixed behavior masks"));
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_mixed(rules: &[AccessRule]) -> Result<(), Error> {
    let mut covered = 0;
    for r in rules {
        if covered & r.mask != 0 {
            return Err(Error::configuration("overlapping mixed behavior masks"));
        }
        covered |= r.mask;
    }
    Ok(())
}

pub(crate) fn apply_mixed_write(rules: &[AccessRule], current: RegData, value: RegData, mask: RegData) -> RegData {
    let mut out = current;
    for r in rules {
        let m = mask & r.mask;
        if m != 0 {
            out = (out & !m) | (apply_scalar_write(r.behavior, current, value, m) & m);
        }
    }
    out
}

pub(crate) fn apply_mixed_read(rules: &[AccessRule], stored: &mut RegData, mask: RegData) -> RegData {
    let (mut out, mut covered) = (0, 0);
    for r in rules {
        let m = mask & r.mask;
        if m != 0 {
            out |= apply_scalar_read(r.behavior, stored, m) & m;
        }
        covered |= r.mask;
    }
    out | (*stored & mask & !covered)
}

/// A scalar rule mask covers the low word of a wide register only.
#[inline(always)]
fn rule_mask(rule: &AccessRule, word: usize) -> RegData {
    if word == 0 {
        rule.mask
    } else {
        0
    }
}

pub(crate) fn apply_wide_mixed_write(
    rules: &[AccessRule],
    out: &mut WideRegData,
    current: &WideRegData,
    value: &WideRegData,
    mask: &WideRegData,
    words: usize,
) {
    *out = *current;
    for r in rules {
        let mut part = WideRegData::ZERO;
        let mut effective = WideRegData::ZERO;
        for i in 0..words {
            let m = mask.word(i) & rule_mask(r, i);
            effective.set_word(i, m);
            if m != 0 {
                part.set_word(i, apply_scalar_write(r.behavior, current.word(i), value.word(i), m));
            }
        }
        out.and_not(&effective, words);
        part.and(&effective, words);
        out.or(&part, words);
    }
    clear_tail(out, words);
}

pub(crate) fn apply_wide_mixed_read(
    rules: &[AccessRule],
    stored: &mut WideRegData,
    mask: &WideRegData,
    words: usize,
    out: &mut WideRegData,
) {
    *out = WideRegData::ZERO;
    let mut covered = WideRegData::ZERO;
    for r in rules {
        for i in 0..words {
            let m = mask.word(i) & rule_mask(r, i);
            if m != 0 {
                let v = apply_scalar_read(r.behavior, &mut stored.0[i], m) & m;
                out.set_word(i, out.word(i) | v);
            }
            covered.set_word(i, covered.word(i) | rule_mask(r, i));
        }
    }
    for i in 0..words {
        out.set_word(i, out.word(i) | (stored.word(i) & mask.word(i) & !covered.word(i)));
    }
    clear_tail(out, words);
}

pub(crate) fn apply_wide_rules_write(
    rules: &[WideAccessRule],
    out: &mut WideRegData,
    current: &WideRegData,
    value: &WideRegData,
    mask: &WideRegData,
    words: usize,
) {
    *out = *current;
    for rule in rules {
        for i in 0..words {
            let m = mask.word(i) & rule.mask.get(i).copied().unwrap_or(0);
            if m != 0 {
                let v = apply_scalar_write(rule.behavior, current.word(i), value.word(i), m);
                out.set_word(i, (out.word(i) & !m) | (v & m));
            }
        }
    }
}

pub(crate) fn apply_wide_rules_read(
    rules: &[WideAccessRule],
    stored: &mut WideRegData,
    mask: &WideRegData,
    words: usize,
    out: &mut WideRegData,
) {
    *out = WideRegData::ZERO;
    for i in 0..words {
        let mut covered = 0;
        let mut value = 0;
        for rule in rules {
            let m = mask.word(i) & rule.mask.get(i).copied().unwrap_or(0);
            if m != 0 {
                value |= apply_scalar_read(rule.behavior, &mut stored.0[i], m) & m;
            }
            covered |= rule.mask.get(i).copied().unwrap_or(0);
        }
        out.set_word(i, value | (stored.word(i) & mask.word(i) & !covered));
    }
}

/// Reset value or writable mask of a declaration. A scalar `RegInit` keeps the
/// descriptor small; wide values reference static words.
#[derive(Clone, Copy)]
pub struct RegInit {
    pub low: RegData,
    pub words: &'static [u64],
    pub all: bool,
}

impl RegInit {
    pub const ZERO: Self = Self {
        low: 0,
        words: &[],
        all: false,
    };
    pub const ALL: Self = Self {
        low: u64::MAX,
        words: &[],
        all: true,
    };

    pub const fn scalar(value: RegData) -> Self {
        Self {
            low: value,
            words: &[],
            all: false,
        }
    }

    /// Little-endian words of a wide value; the register width masks the top word.
    pub const fn words(words: &'static [u64]) -> Self {
        Self {
            low: if words.is_empty() { 0 } else { words[0] },
            words,
            all: false,
        }
    }

    pub(crate) fn to_wide(&self, bits: u32) -> WideRegData {
        if self.all {
            WideRegData::mask(bits)
        } else if self.words.is_empty() {
            WideRegData::from_u64(self.low)
        } else {
            let mut out = WideRegData::ZERO;
            for (i, &w) in self.words.iter().enumerate().take(WideRegData::limbs(bits)) {
                out.set_word(i, w);
            }
            out.and(&WideRegData::mask(bits), WideRegData::limbs(bits));
            out
        }
    }
}
