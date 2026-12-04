//! Dedicated GPU memory of a process, from the "GPU Process Memory" performance counters.

use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_LARGE, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhExpandWildCardPathW, PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// Sum of a "GPU Process Memory" counter ("Dedicated Usage", "Shared Usage") over the process's
/// adapters, in bytes; None if the counters cannot be read.
pub fn usage(pid: u32, counter: &str) -> Option<u64> {
    let pattern = HSTRING::from(format!(r"\GPU Process Memory(pid_{pid}_*)\{counter}"));
    let mut len = 0u32;
    unsafe {
        let _ = PdhExpandWildCardPathW(PCWSTR::null(), &pattern, None, &mut len, 0);
        if len == 0 {
            return Some(0);
        }
        let mut buf = vec![0u16; len as usize];
        if PdhExpandWildCardPathW(PCWSTR::null(), &pattern, Some(PWSTR(buf.as_mut_ptr())), &mut len, 0) != 0 {
            return None;
        }
        let paths: Vec<String> = buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect();
        if paths.is_empty() {
            return Some(0);
        }
        let mut q = Default::default();
        if PdhOpenQueryW(PCWSTR::null(), 0, &mut q) != 0 {
            return None;
        }
        let mut counters = Vec::new();
        for p in &paths {
            let mut c = Default::default();
            if PdhAddEnglishCounterW(q, &HSTRING::from(p.as_str()), 0, &mut c) == 0 {
                counters.push(c);
            }
        }
        let mut total = 0u64;
        if PdhCollectQueryData(q) == 0 {
            for c in counters {
                let mut v = PDH_FMT_COUNTERVALUE::default();
                if PdhGetFormattedCounterValue(c, PDH_FMT_LARGE, None, &mut v) == 0 {
                    total += v.Anonymous.largeValue.max(0) as u64;
                }
            }
        }
        let _ = PdhCloseQuery(q);
        Some(total)
    }
}
