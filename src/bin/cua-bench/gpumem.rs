//! Dedicated GPU memory of a process, from the "GPU Process Memory" performance counters.

use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE, PDH_FMT_LARGE, PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData,
    PdhExpandWildCardPathW, PdhGetFormattedCounterValue, PdhOpenQueryW,
};
use windows::core::{HSTRING, PCWSTR, PWSTR};

/// Sum of a "GPU Process Memory" counter ("Dedicated Usage", "Shared Usage") over the process's
/// adapters, in bytes; None if the counters cannot be read.
pub fn usage(pid: u32, counter: &str) -> Option<u64> {
    by_adapter(pid, counter).map(|v| v.iter().map(|(_, b)| b).sum())
}

/// A "GPU Process Memory" counter of the process on each adapter: (the adapter's LUID as the
/// counter instance names it, "0x00000000_0x0000D2C5", bytes); None if the counters cannot be read.
pub fn by_adapter(pid: u32, counter: &str) -> Option<Vec<(String, u64)>> {
    let pattern = HSTRING::from(format!(r"\GPU Process Memory(pid_{pid}_*)\{counter}"));
    let mut len = 0u32;
    unsafe {
        let _ = PdhExpandWildCardPathW(PCWSTR::null(), &pattern, None, &mut len, 0);
        if len == 0 {
            return Some(Vec::new());
        }
        let mut buf = vec![0u16; len as usize];
        if PdhExpandWildCardPathW(PCWSTR::null(), &pattern, Some(PWSTR(buf.as_mut_ptr())), &mut len, 0) != 0 {
            return None;
        }
        let paths: Vec<String> = buf.split(|&c| c == 0).filter(|s| !s.is_empty()).map(String::from_utf16_lossy).collect();
        if paths.is_empty() {
            return Some(Vec::new());
        }
        let mut q = Default::default();
        if PdhOpenQueryW(PCWSTR::null(), 0, &mut q) != 0 {
            return None;
        }
        let mut counters = Vec::new();
        for p in &paths {
            let mut c = Default::default();
            if PdhAddEnglishCounterW(q, &HSTRING::from(p.as_str()), 0, &mut c) == 0 {
                counters.push((luid_of(p), c));
            }
        }
        let mut found = Vec::new();
        if PdhCollectQueryData(q) == 0 {
            for (luid, c) in counters {
                let mut v = PDH_FMT_COUNTERVALUE::default();
                if PdhGetFormattedCounterValue(c, PDH_FMT_LARGE, None, &mut v) == 0 {
                    found.push((luid, v.Anonymous.largeValue.max(0) as u64));
                }
            }
        }
        let _ = PdhCloseQuery(q);
        Some(found)
    }
}

/// "0x00000000_0x0000D2C5" out of "...(pid_1234_luid_0x00000000_0x0000D2C5_phys_0)\...".
fn luid_of(path: &str) -> String {
    let rest = path.split_once("luid_").map_or("", |(_, r)| r);
    rest.split_once("_phys").map_or(rest, |(l, _)| l).to_string()
}

/// The DXGI name of the adapter with this LUID ("0x00000000_0x0000D2C5").
pub fn adapter_name(luid: &str) -> Option<String> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let mut i = 0;
    while let Ok(a) = unsafe { factory.EnumAdapters1(i) } {
        let d = unsafe { a.GetDesc1() }.ok()?;
        if format!("0x{:08X}_0x{:08X}", d.AdapterLuid.HighPart as u32, d.AdapterLuid.LowPart).eq_ignore_ascii_case(luid) {
            let end = d.Description.iter().position(|&c| c == 0).unwrap_or(d.Description.len());
            return Some(String::from_utf16_lossy(&d.Description[..end]));
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_adapter_is_read_from_the_counter_instance() {
        let path = r"\GPU Process Memory(pid_1234_luid_0x00000000_0x0000D2C5_phys_0)\Dedicated Usage";
        assert_eq!(super::luid_of(path), "0x00000000_0x0000D2C5");
        assert_eq!(super::luid_of(r"\GPU Process Memory(pid_1)\Dedicated Usage"), "");
    }
}
