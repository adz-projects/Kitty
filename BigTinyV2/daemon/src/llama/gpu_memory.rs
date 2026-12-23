//! How much of each graphics card's own memory all programs together are using
//! (Windows).
//!
//! llama.cpp's own figure cannot say: Windows gives every program a budget of
//! nearly the whole card and makes room by moving other programs' memory out.
//! Filling a card a game is using "works", and the game stutters. The usage
//! comes from the counter Task Manager reads, one per adapter id, and the
//! adapter's name and size from the table DirectX keeps in the registry.

use super::plan::Device;

/// Lower each dedicated card's `free_mib` to what is really unused. A card
/// that cannot be matched keeps the figure it has.
pub fn correct(devices: &mut [Device]) {
    #[cfg(windows)]
    {
        let cards = cards();
        for d in devices.iter_mut().filter(|d| !d.integrated) {
            if let Some(unused) = unused_mib(&d.name, &cards) {
                d.free_mib = d.free_mib.min(unused);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = devices;
}

/// A card with memory of its own.
#[cfg_attr(not(windows), allow(dead_code))]
struct Card {
    name: String,
    total: u64,
    used: u64,
}

/// What is unused on the card called `name`; of two alike, the fuller.
#[cfg_attr(not(windows), allow(dead_code))]
fn unused_mib(name: &str, cards: &[Card]) -> Option<u64> {
    cards
        .iter()
        .filter(|c| c.name.eq_ignore_ascii_case(name))
        .map(|c| c.total.saturating_sub(c.used) >> 20)
        .min()
}

/// `luid_0x00000000_0x0001be9d_phys_0` as the registry writes it, `0x1be9d`.
#[cfg_attr(not(windows), allow(dead_code))]
fn luid(instance: &str) -> Option<u64> {
    let mut parts = instance.split('_').skip_while(|p| *p != "luid").skip(1);
    let mut hex = || u64::from_str_radix(parts.next()?.strip_prefix("0x")?, 16).ok();
    Some(hex()? << 32 | hex()?)
}

#[cfg(windows)]
fn cards() -> Vec<Card> {
    let Some(used) =
        crate::win_counters::Counters::open("\\GPU Adapter Memory(*)\\Dedicated Usage")
            .and_then(|c| c.read())
    else {
        return Vec::new();
    };
    registry::adapters()
        .into_iter()
        .filter_map(|a| {
            // Adapter ids change with every start of Windows, so an entry left
            // from an earlier one matches no counter.
            let used = used.iter().find(|(i, _)| luid(i) == Some(a.luid))?.1;
            Some(Card {
                name: a.name,
                total: a.memory,
                used: used.max(0.0) as u64,
            })
        })
        .collect()
}

#[cfg(windows)]
mod registry {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_READ, RRF_RT_REG_QWORD, RRF_RT_REG_SZ,
    };

    pub struct Adapter {
        pub luid: u64,
        pub name: String,
        pub memory: u64,
    }

    fn z(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The adapters DirectX knows.
    pub fn adapters() -> Vec<Adapter> {
        let mut root: HKEY = std::ptr::null_mut();
        let path = z("SOFTWARE\\Microsoft\\DirectX");
        // SAFETY: a NUL-terminated path and a valid out-pointer.
        if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut root) } != 0
        {
            return Vec::new();
        }
        let mut out = Vec::new();
        for index in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            // SAFETY: `name` holds `len` characters; the other outputs are
            // optional.
            let status = unsafe {
                RegEnumKeyExW(
                    root,
                    index,
                    name.as_mut_ptr(),
                    &mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if status != 0 {
                break;
            }
            if let (Some(luid), Some(memory), Some(text)) = (
                number(root, &name, "AdapterLuid"),
                number(root, &name, "DedicatedVideoMemory"),
                string(root, &name, "Description"),
            ) {
                out.push(Adapter {
                    luid,
                    name: text,
                    memory,
                });
            }
        }
        // SAFETY: opened above, closed once.
        unsafe { RegCloseKey(root) };
        out
    }

    fn number(root: HKEY, key: &[u16], value: &str) -> Option<u64> {
        let (mut out, mut size) = (0u64, 8u32);
        // SAFETY: `out` holds the 8 bytes `size` says; names are
        // NUL-terminated.
        let status = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                z(value).as_ptr(),
                RRF_RT_REG_QWORD,
                std::ptr::null_mut(),
                (&mut out as *mut u64).cast(),
                &mut size,
            )
        };
        (status == 0).then_some(out)
    }

    fn string(root: HKEY, key: &[u16], value: &str) -> Option<String> {
        let mut out = [0u16; 256];
        let mut size = std::mem::size_of_val(&out) as u32;
        // SAFETY: `out` holds the bytes `size` says; names are
        // NUL-terminated.
        let status = unsafe {
            RegGetValueW(
                root,
                key.as_ptr(),
                z(value).as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                out.as_mut_ptr().cast(),
                &mut size,
            )
        };
        let chars = out.iter().position(|c| *c == 0)?;
        (status == 0).then(|| String::from_utf16_lossy(&out[..chars]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_counters_adapter_id_is_read() {
        assert_eq!(luid("luid_0x00000000_0x0001be9d_phys_0"), Some(0x1be9d));
        assert_eq!(
            luid("luid_0x00000001_0x00000002_phys_0"),
            Some(0x1_0000_0002)
        );
        assert_eq!(luid("something else"), None);
    }

    #[test]
    fn what_is_unused_is_the_cards_memory_less_all_use_of_it() {
        let card = |name: &str, total: u64, used: u64| Card {
            name: name.into(),
            total: total << 20,
            used: used << 20,
        };
        let cards = [
            card("A", 4000, 1500),
            card("B", 8000, 100),
            card("B", 8000, 7000),
        ];
        assert_eq!(unused_mib("a", &cards), Some(2500));
        assert_eq!(unused_mib("B", &cards), Some(1000));
        assert_eq!(unused_mib("C", &cards), None);
    }

    /// The counters and the table are there on this machine, whatever its
    /// graphics hardware (a CI runner has none with memory of its own).
    #[cfg(windows)]
    #[test]
    fn reading_the_cards_does_not_fail() {
        for c in cards() {
            assert!(!c.name.is_empty());
        }
    }
}
