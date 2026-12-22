// SPDX-License-Identifier: GPL-2.0-only
//! A late RTL8125 on the Gigabyte B650's AMD switch. The caller owns all
//! configuration before containment. Only the leaf port may change.
use crate::bus::pci::Address;
use alloc::vec::Vec;
use core::ops::Range;

const MIB: u64 = 1 << 20;
const fn at(bus: u8, device: u8, function: u8) -> Address {
    Address {
        segment: 0,
        bus,
        device,
        function,
    }
}
const ROOT: Address = at(0, 2, 1);
const SWITCH: Address = at(5, 0, 0);
pub const PORT: Address = at(6, 3, 0);
pub const NIC: Address = at(10, 0, 0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub old_word: u32,
    pub new_word: u32,
    pub command: u16,
}

fn memory(word: u32) -> Option<Range<u64>> {
    let start = u64::from(word & 0xfff0) << 16;
    let end = (u64::from((word >> 16) & 0xfff0) + 16) << 16;
    (start < end).then_some(start..end)
}

fn free_page(
    parent: Range<u64>,
    used: &[Range<u64>],
    mut allowed: impl FnMut(u64, u64) -> bool,
) -> Option<u32> {
    (parent.start..parent.end)
        .step_by(MIB as usize)
        .find_map(|start| {
            let end = start + MIB;
            if start == 0
                || end > parent.end
                || used.iter().any(|r| r.start < end && start < r.end)
                || !allowed(start, end)
            {
                return None;
            }
            Some(start as u32 | (start >> 16) as u32)
        })
}

/// Check the actual route, not just the endpoint ID. Refuse ambiguous
/// ownership, non-bridge peers and any failed configuration read.
pub fn plan(
    mut read: impl FnMut(Address, u16) -> Option<u32>,
    allowed: impl FnMut(u64, u64) -> bool,
) -> Result<Option<Plan>, &'static str> {
    if read(ROOT, 0) != Some(0x14db_1022)
        || read(SWITCH, 0) != Some(0x43f4_1022)
        || read(PORT, 0) != Some(0x43f5_1022)
        || read(NIC, 0) != Some(0x8125_10ec)
        || read(NIC, 0x2c) != Some(0xe000_1458)
    {
        return Ok(None);
    }
    let mut get = |a, o| read(a, o).ok_or("PCI configuration unavailable");
    let old_word = get(PORT, 0x20)?;
    let command = get(PORT, 4)? as u16;
    let existing = memory(old_word);
    if existing.is_some() && command & 2 != 0 {
        return Ok(None);
    }
    if command == u16::MAX
        || old_word & 0x000f_000f != 0
        || get(NIC, 8)? >> 8 != 0x020000
        || get(NIC, 0xc)? & 0xff0000 != 0
        || get(NIC, 4)? & 7 != 0
        || get(NIC, 0x30)? & 1 != 0
    {
        return Err("endpoint active or unexpected PCI layout");
    }
    for offset in (0x10..=0x24).step_by(4) {
        if get(NIC, offset)? & !0xf != 0 {
            return Err("endpoint BAR already assigned");
        }
    }
    let mut parent = MIB..(1u64 << 32);
    for (a, secondary) in [(ROOT, 5), (SWITCH, 6), (PORT, 10)] {
        let route = get(a, 0x18)?;
        let last = (route >> 16) as u8;
        if route as u8 != a.bus
            || (route >> 8) as u8 != secondary
            || last < 10
            || (a == PORT && last != 10)
            || get(a, 8)? >> 8 != 0x060400
            || (get(a, 0xc)? >> 16) & 0x7f != 1
            || get(a, 0x3c)? & 0x0040_0000 != 0
        {
            return Err("unexpected PCIe bridge route");
        }
        if a != PORT {
            let word = get(a, 0x20)?;
            if word & 0x000f_000f != 0 || get(a, 4)? & 2 == 0 {
                return Err("upstream forwarding unavailable");
            }
            let r = memory(word).ok_or("upstream memory window closed")?;
            parent.start = parent.start.max(r.start);
            parent.end = parent.end.min(r.end);
        }
    }
    let mut used = Vec::new();
    for bus in [5, 6, 10] {
        for devfn in 0u8..=255 {
            let a = at(bus, devfn >> 3, devfn & 7);
            if a == NIC {
                continue;
            }
            let id = get(a, 0)?;
            if id == u32::MAX {
                continue;
            }
            if a == SWITCH {
                continue;
            }
            if bus != 6
                || id != 0x43f5_1022
                || (get(a, 0xc)? >> 16) & 0x7f != 1
                || get(a, 8)? >> 8 != 0x060400
                || get(a, 0x10)? != 0
                || get(a, 0x14)? != 0
                || get(a, 0x38)? & 1 != 0
            {
                return Err("shared path or switch BAR in use");
            }
            if a != PORT {
                let route = get(a, 0x18)?;
                if (route >> 8) as u8 <= 10 && (route >> 16) as u8 >= 10 {
                    return Err("another port routes the NIC bus");
                }
                let word = get(a, 0x20)?;
                if word & 0x000f_000f != 0 {
                    return Err("invalid peer memory range");
                }
                if let Some(span) = memory(word) {
                    used.push(span);
                }
            }
            let pref = get(a, 0x24)?;
            let upper = match pref & 0x000f_000f {
                0 => (0, 0),
                0x0001_0001 => (u64::from(get(a, 0x28)?), u64::from(get(a, 0x2c)?)),
                _ => return Err("invalid prefetchable window"),
            };
            let first = upper.0 << 32 | u64::from(pref & 0xfff0) << 16;
            let last = upper.1 << 32 | u64::from((pref >> 16) & 0xfff0) << 16 | (MIB - 1);
            if first <= last {
                if a == PORT && command & 2 == 0 && last >= MIB {
                    return Err("port has another disabled range");
                }
                used.push(first..last.saturating_add(1));
            }
        }
    }
    if let Some(r) = existing {
        if r.end - r.start != MIB || r.start < parent.start || r.end > parent.end {
            return Err("existing disabled window is not a dedicated 1 MiB range");
        }
        parent = r;
    }
    let new_word =
        free_page(parent, &used, allowed).ok_or("no unused 1 MiB in upstream windows")?;
    Ok(Some(Plan {
        old_word,
        new_word,
        command,
    }))
}

/// Each write includes a readback. On error, true means no change or a
/// verified rollback. False means the fabric must not be used.
pub fn apply(
    p: Plan,
    mut io: impl FnMut(usize, u16, Option<u32>) -> Option<u32>,
) -> Result<(), bool> {
    let old = u32::from(p.command);
    if io(0, 4, None) != Some(0x43f5_1022)
        || io(4, 2, None) != Some(old)
        || io(0x20, 4, None) != Some(p.old_word)
    {
        return Err(true);
    }
    let change = p.old_word != p.new_word;
    if change && io(0x20, 4, Some(p.new_word)) != Some(p.new_word) {
        return Err(io(0x20, 4, Some(p.old_word)) == Some(p.old_word));
    }
    if old & 2 == 0 && io(4, 2, Some(old | 2)) != Some(old | 2) {
        let restored = io(4, 2, Some(old)) == Some(old);
        let window = !change || io(0x20, 4, Some(p.old_word)) == Some(p.old_word);
        return Err(restored && window);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    const PEER: Address = at(6, 1, 0);
    fn fixture(a: Address, o: u16) -> Option<u32> {
        if ![ROOT, SWITCH, PORT, NIC, PEER].contains(&a) {
            return Some(u32::MAX);
        }
        Some(match (a, o) {
            (ROOT, 0) => 0x14db_1022,
            (SWITCH, 0) => 0x43f4_1022,
            (NIC, 0) => 0x8125_10ec,
            (NIC, 0x2c) => 0xe000_1458,
            (NIC, 8) => 0x0200_0005,
            (NIC, 0x18 | 0x20) => 4,
            (NIC, _) => 0,
            (_, 0) => 0x43f5_1022,
            (ROOT | SWITCH, 4) => 6,
            (_, 8) => 0x0604_0001,
            (_, 0xc) => 0x10000,
            (ROOT, 0x18) => 0x110500,
            (SWITCH, 0x18) => 0x110605,
            (PORT, 0x18) => 0x0a0a06,
            (PEER, 0x18) => 0x080806,
            (ROOT | SWITCH, 0x20) => 0x90209000,
            (PEER, 0x20) => 0x90009000,
            (PORT, 0x20) | (_, 0x24) => 0xfff0,
            _ => 0,
        })
    }
    #[test]
    fn selects_only_unused_and_host_approved_space() {
        let p = plan(fixture, |start, _| start != 0x90100000)
            .unwrap()
            .unwrap();
        assert_eq!(p.new_word, 0x90209020);
        assert!(plan(fixture, |_, _| false).is_err());
        let overlap = |a, o| {
            if (a, o) == (PEER, 0x20) {
                Some(0x90209000)
            } else {
                fixture(a, o)
            }
        };
        assert!(plan(overlap, |_, _| true).is_err());
        let pref = |a, o| {
            if (a, o) == (PEER, 0x24) {
                Some(0x90109010)
            } else {
                fixture(a, o)
            }
        };
        assert_eq!(
            plan(pref, |_, _| true).unwrap().unwrap().new_word,
            0x90209020
        );
    }
    #[test]
    fn no_reassignment_of_active_or_shared_devices() {
        for (addr, offset, value) in [
            (NIC, 4, 2),
            (NIC, 0x18, 0x90000004),
            (PEER, 0x18, 0x0a0806),
            (at(10, 0, 1), 0, 0x812510ec),
            (SWITCH, 0x20, 0xfff0),
            (PORT, 0x18, 0x0b0a06),
        ] {
            let read = |a, o| {
                if (a, o) == (addr, offset) {
                    Some(value)
                } else {
                    fixture(a, o)
                }
            };
            assert!(plan(read, |_, _| true).is_err());
        }
        let other = |a, o| {
            if (a, o) == (NIC, 0x2c) {
                Some(0)
            } else {
                fixture(a, o)
            }
        };
        assert_eq!(plan(other, |_, _| true), Ok(None));
        let open = |a, o| match (a, o) {
            (PORT, 4) => Some(2),
            (PORT, 0x20) => Some(0x90109010),
            _ => fixture(a, o),
        };
        assert_eq!(plan(open, |_, _| true), Ok(None));
    }
    #[test]
    fn readback_and_rollback_preserve_bus_master_and_other_command_bits() {
        let mut p = plan(fixture, |_, _| true).unwrap().unwrap();
        p.command = 0x400;
        for fail in [0, 1, 2, 3] {
            let mut word = p.old_word;
            let mut cmd = 0x400;
            let result = apply(p, |offset, width, value| {
                let reg = match (offset, width) {
                    (0, 4) => return Some(0x43f51022),
                    (4, 2) => &mut cmd,
                    (0x20, 4) => &mut word,
                    _ => panic!(),
                };
                if let Some(v) = value {
                    *reg = v;
                    if (fail == 1 && v == p.new_word)
                        || (fail >= 2 && v == 0x402)
                        || (fail == 3 && v == p.old_word)
                    {
                        return None;
                    }
                }
                Some(*reg)
            });
            if fail == 0 {
                assert_eq!(result, Ok(()));
                assert_eq!((word, cmd), (p.new_word, 0x402));
            } else {
                assert_eq!(result, Err(fail != 3));
                assert_eq!((word, cmd), (p.old_word, 0x400));
            }
        }
    }
}
