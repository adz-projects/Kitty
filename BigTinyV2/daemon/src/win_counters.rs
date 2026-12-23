//! Windows performance counters, read by wildcard path: one value per instance.

use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
    PDH_MORE_DATA,
};

/// An open query over one counter path, such as
/// `\GPU Engine(*engtype_3D)\Utilization Percentage`.
pub struct Counters {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

impl Counters {
    /// Open and collect once: a rate counter needs a second collection, which
    /// [`Self::read`] makes.
    pub fn open(path: &str) -> Option<Self> {
        let mut query = std::ptr::null_mut();
        // SAFETY: null data source = live counters; valid out-pointer.
        if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } != 0 {
            return None;
        }
        // Closed on every path from here on.
        let mut open = Self {
            query,
            counter: std::ptr::null_mut(),
        };
        let path: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `query` is open; `path` is NUL-terminated UTF-16.
        if unsafe { PdhAddEnglishCounterW(query, path.as_ptr(), 0, &mut open.counter) } != 0 {
            return None;
        }
        // SAFETY: `query` is open.
        unsafe { PdhCollectQueryData(query) };
        Some(open)
    }

    /// Each instance's name and value now.
    pub fn read(&self) -> Option<Vec<(String, f64)>> {
        // SAFETY: `query` is open.
        if unsafe { PdhCollectQueryData(self.query) } != 0 {
            return None;
        }
        let (mut bytes, mut count) = (0u32, 0u32);
        // SAFETY: a null buffer with size 0 asks for the size needed.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                std::ptr::null_mut(),
            )
        };
        if status != PDH_MORE_DATA || bytes == 0 {
            return (count == 0).then(Vec::new);
        }
        // 8-byte aligned storage for the items plus their name strings.
        let mut buf = vec![0u64; (bytes as usize).div_ceil(8)];
        let items = buf.as_mut_ptr() as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
        // SAFETY: `buf` holds `bytes` bytes, aligned for the item type.
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut bytes,
                &mut count,
                items,
            )
        };
        if status != 0 {
            return None;
        }
        let mut out = Vec::with_capacity(count as usize);
        for n in 0..count as usize {
            // SAFETY: PDH wrote `count` items at the start of `buf`.
            let item = unsafe { &*items.add(n) };
            // CStatus 0 (valid) or 1 (new data) carry a value.
            if item.FmtValue.CStatus <= 1 {
                // SAFETY: PDH_FMT_DOUBLE fills `doubleValue`.
                let value = unsafe { item.FmtValue.Anonymous.doubleValue };
                // SAFETY: `szName` points at a NUL-terminated string in `buf`.
                out.push((unsafe { wide(item.szName) }, value));
            }
        }
        Some(out)
    }
}

impl Drop for Counters {
    fn drop(&mut self) {
        // SAFETY: `query` is open and closed once, here.
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// # Safety
/// `text` is null or points at a NUL-terminated UTF-16 string.
unsafe fn wide(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut len = 0;
    while *text.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(text, len))
}
