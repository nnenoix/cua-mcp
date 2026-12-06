//! Cross-platform ONNX Runtime C API v17+ backend loaded dynamically at runtime
//! (`onnxruntime.dll` on Windows, `libonnxruntime.so` on Linux).
//! Zero compile-time C++ or crate dependencies; shares all preprocessing, letterbox, DETR, and
//! YOLO decoding with `src/vision/detect.rs`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::{
    Detection, Device, Region, Spec, decode, decode_yolo, merge_tile_detections, model_input_with_stride, pick_outputs, preprocess,
    preprocess_letterbox, tile_regions,
};
use crate::engine::Frame;

const ORT_API_VERSION: u32 = 17;
const ORT_LOGGING_LEVEL_ERROR: c_int = 3;
const ORT_ENABLE_ALL: c_int = 99;
const ORT_ARENA_ALLOCATOR: c_int = 1;
const ORT_MEM_TYPE_DEFAULT: c_int = 0;
const ONNX_FLOAT: c_int = 1;
const ONNX_FLOAT16: c_int = 10;
const THREADS: c_int = 2;

#[cfg(windows)]
type OsChar = u16;
#[cfg(unix)]
type OsChar = c_char;

#[repr(C)]
struct OrtApiBase {
    get_api: unsafe extern "system" fn(u32) -> *const *const c_void,
    get_version_string: unsafe extern "system" fn() -> *const c_char,
}

#[derive(Clone, Copy)]
struct OrtFns {
    get_error_message: unsafe extern "system" fn(*const c_void) -> *const c_char,
    create_env: unsafe extern "system" fn(c_int, *const c_char, *mut *mut c_void) -> *mut c_void,
    create_session: unsafe extern "system" fn(*const c_void, *const OsChar, *const c_void, *mut *mut c_void) -> *mut c_void,
    run: unsafe extern "system" fn(
        *mut c_void,
        *const c_void,
        *const *const c_char,
        *const *const c_void,
        usize,
        *const *const c_char,
        usize,
        *mut *mut c_void,
    ) -> *mut c_void,
    create_session_options: unsafe extern "system" fn(*mut *mut c_void) -> *mut c_void,
    set_graph_opt: unsafe extern "system" fn(*mut c_void, c_int) -> *mut c_void,
    set_intra_threads: unsafe extern "system" fn(*mut c_void, c_int) -> *mut c_void,
    set_inter_threads: unsafe extern "system" fn(*mut c_void, c_int) -> *mut c_void,
    input_count: unsafe extern "system" fn(*const c_void, *mut usize) -> *mut c_void,
    output_count: unsafe extern "system" fn(*const c_void, *mut usize) -> *mut c_void,
    input_type_info: unsafe extern "system" fn(*const c_void, usize, *mut *mut c_void) -> *mut c_void,
    output_type_info: unsafe extern "system" fn(*const c_void, usize, *mut *mut c_void) -> *mut c_void,
    input_name: unsafe extern "system" fn(*const c_void, usize, *mut c_void, *mut *mut c_char) -> *mut c_void,
    output_name: unsafe extern "system" fn(*const c_void, usize, *mut c_void, *mut *mut c_char) -> *mut c_void,
    create_tensor_with_data:
        unsafe extern "system" fn(*const c_void, *mut c_void, usize, *const i64, usize, c_int, *mut *mut c_void) -> *mut c_void,
    get_tensor_data: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> *mut c_void,
    cast_type_to_tensor: unsafe extern "system" fn(*const c_void, *mut *const c_void) -> *mut c_void,
    tensor_elem_type: unsafe extern "system" fn(*const c_void, *mut c_int) -> *mut c_void,
    dims_count: unsafe extern "system" fn(*const c_void, *mut usize) -> *mut c_void,
    get_dims: unsafe extern "system" fn(*const c_void, *mut i64, usize) -> *mut c_void,
    tensor_type_and_shape: unsafe extern "system" fn(*const c_void, *mut *mut c_void) -> *mut c_void,
    create_cpu_mem_info: unsafe extern "system" fn(c_int, c_int, *mut *mut c_void) -> *mut c_void,
    allocator_free: unsafe extern "system" fn(*mut c_void, *mut c_void) -> *mut c_void,
    default_allocator: unsafe extern "system" fn(*mut *mut c_void) -> *mut c_void,
    release_env: unsafe extern "system" fn(*mut c_void),
    release_status: unsafe extern "system" fn(*mut c_void),
    release_mem_info: unsafe extern "system" fn(*mut c_void),
    release_session: unsafe extern "system" fn(*mut c_void),
    release_value: unsafe extern "system" fn(*mut c_void),
    release_type_info: unsafe extern "system" fn(*mut c_void),
    release_tensor_info: unsafe extern "system" fn(*mut c_void),
    release_session_options: unsafe extern "system" fn(*mut c_void),
}

unsafe fn slot<T: Copy>(table: *const *const c_void, idx: usize) -> T {
    let ptr = unsafe { *table.add(idx) };
    assert!(!ptr.is_null(), "OrtApi slot {idx} is null");
    unsafe { std::mem::transmute_copy(&ptr) }
}

fn candidate_lib_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(p) = std::env::var("CUA_ONNXRUNTIME_LIB")
        && !p.trim().is_empty()
    {
        out.push(PathBuf::from(p));
    }
    let data_lib = crate::config::data_dir_path().join("lib");
    #[cfg(windows)]
    {
        out.push(data_lib.join("onnxruntime.dll"));
        if let Ok(exe) = std::env::current_exe()
            && let Some(dir) = exe.parent()
        {
            out.push(dir.join("onnxruntime.dll"));
        }
    }
    #[cfg(unix)]
    {
        out.push(data_lib.join("libonnxruntime.so"));
        out.push(data_lib.join("libonnxruntime.so.1"));
        for abs in [
            "/usr/local/lib/libonnxruntime.so",
            "/usr/lib/x86_64-linux-gnu/libonnxruntime.so",
            "/usr/lib/aarch64-linux-gnu/libonnxruntime.so",
            "/usr/lib/libonnxruntime.so",
            "/usr/lib64/libonnxruntime.so",
        ] {
            out.push(PathBuf::from(abs));
        }
    }
    out
}

#[cfg(unix)]
fn dlopen_path(p: &Path) -> Option<*mut c_void> {
    let c = CString::new(p.to_string_lossy().as_bytes()).ok()?;
    let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    (!h.is_null()).then_some(h)
}

#[cfg(unix)]
fn dlopen_default() -> Option<(*mut c_void, PathBuf)> {
    for name in ["libonnxruntime.so", "libonnxruntime.so.1"] {
        if let Ok(c) = CString::new(name) {
            let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !h.is_null() {
                return Some((h, PathBuf::from(name)));
            }
        }
    }
    None
}

#[cfg(unix)]
unsafe fn dlsym_base(h: *mut c_void) -> Option<*const c_void> {
    let sym = CString::new("OrtGetApiBase").unwrap();
    let raw = unsafe { libc::dlsym(h, sym.as_ptr()) };
    (!raw.is_null()).then_some(raw as *const c_void)
}

#[cfg(windows)]
fn dlopen_path(p: &Path) -> Option<*mut c_void> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;
    use windows::core::PCWSTR;
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(Some(0)).collect();
    let h = unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) }.ok()?;
    (!h.is_invalid()).then_some(h.0)
}

#[cfg(windows)]
fn dlopen_default() -> Option<(*mut c_void, PathBuf)> {
    // Only check explicit CUA_ONNXRUNTIME_LIB / data_dir\lib / exe_dir on Windows so we never
    // accidentally bind an outdated system32 onnxruntime.dll lacking ORT C API v17+.
    None
}

#[cfg(windows)]
unsafe fn dlsym_base(h: *mut c_void) -> Option<*const c_void> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::System::LibraryLoader::GetProcAddress;
    use windows::core::PCSTR;
    let proc = unsafe { GetProcAddress(HMODULE(h), PCSTR(c"OrtGetApiBase".as_ptr().cast())) }?;
    Some(proc as *const c_void)
}

pub fn find_runtime_lib() -> Option<PathBuf> {
    if let Some(p) = candidate_lib_paths().into_iter().find(|p| p.is_file()) {
        return Some(p);
    }
    #[cfg(unix)]
    {
        for name in ["libonnxruntime.so", "libonnxruntime.so.1"] {
            if let Ok(c) = CString::new(name) {
                let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
                if !h.is_null() {
                    unsafe { libc::dlclose(h) };
                    return Some(PathBuf::from(name));
                }
            }
        }
    }
    None
}

pub fn runtime_available() -> bool {
    find_runtime_lib().is_some()
}

fn load_ort() -> Result<OrtFns, String> {
    static ORT: OnceLock<Result<OrtFns, String>> = OnceLock::new();
    ORT.get_or_init(|| {
        let mut handle: Option<*mut c_void> = None;
        for p in candidate_lib_paths() {
            if p.is_file()
                && let Some(h) = dlopen_path(&p)
            {
                handle = Some(h);
                break;
            }
        }
        if handle.is_none()
            && let Some((h, _)) = dlopen_default()
        {
            handle = Some(h);
        }
        let Some(handle) = handle else {
            let dir = crate::config::data_dir_path().join("lib");
            let lib_name = if cfg!(windows) { "onnxruntime.dll" } else { "libonnxruntime.so" };
            return Err(format!("{lib_name} not found; place it in {} or set CUA_ONNXRUNTIME_LIB", dir.display()));
        };
        let raw = unsafe { dlsym_base(handle) }.ok_or("onnxruntime library does not export OrtGetApiBase")?;
        let get_base: unsafe extern "system" fn() -> *const OrtApiBase = unsafe { std::mem::transmute(raw) };
        let base = unsafe { get_base() };
        if base.is_null() {
            return Err("OrtGetApiBase returned null".into());
        }
        let table = unsafe { ((*base).get_api)(ORT_API_VERSION) };
        if table.is_null() {
            let ver = unsafe {
                let p = ((*base).get_version_string)();
                if p.is_null() { "unknown".into() } else { CStr::from_ptr(p).to_string_lossy().into_owned() }
            };
            return Err(format!("ONNX Runtime {ver} does not support C API v{ORT_API_VERSION} (need >= 1.17)"));
        }
        // Indices verified against official ONNX Runtime C API v17+ (`struct OrtApi`, non-wasm).
        unsafe {
            Ok(OrtFns {
                get_error_message: slot(table, 2),
                create_env: slot(table, 3),
                create_session: slot(table, 7),
                run: slot(table, 9),
                create_session_options: slot(table, 10),
                set_graph_opt: slot(table, 23),
                set_intra_threads: slot(table, 24),
                set_inter_threads: slot(table, 25),
                input_count: slot(table, 30),
                output_count: slot(table, 31),
                input_type_info: slot(table, 33),
                output_type_info: slot(table, 34),
                input_name: slot(table, 36),
                output_name: slot(table, 37),
                create_tensor_with_data: slot(table, 49),
                get_tensor_data: slot(table, 51),
                cast_type_to_tensor: slot(table, 55),
                tensor_elem_type: slot(table, 60),
                dims_count: slot(table, 61),
                get_dims: slot(table, 62),
                tensor_type_and_shape: slot(table, 65),
                create_cpu_mem_info: slot(table, 69),
                allocator_free: slot(table, 76),
                default_allocator: slot(table, 78),
                release_env: slot(table, 92),
                release_status: slot(table, 93),
                release_mem_info: slot(table, 94),
                release_session: slot(table, 95),
                release_value: slot(table, 96),
                release_type_info: slot(table, 98),
                release_tensor_info: slot(table, 99),
                release_session_options: slot(table, 100),
            })
        }
    })
    .clone()
}

impl OrtFns {
    unsafe fn check(&self, status: *mut c_void, ctx: &str) -> Result<(), String> {
        if status.is_null() {
            return Ok(());
        }
        let msg = unsafe {
            let p = (self.get_error_message)(status);
            let s = if p.is_null() { "unknown error".into() } else { CStr::from_ptr(p).to_string_lossy().into_owned() };
            (self.release_status)(status);
            s
        };
        Err(format!("{ctx}: {msg}"))
    }

    unsafe fn tensor_shape_and_type(&self, type_info: *const c_void) -> Result<(Vec<i64>, c_int), String> {
        let mut tinfo: *const c_void = std::ptr::null();
        unsafe { self.check((self.cast_type_to_tensor)(type_info, &mut tinfo), "cast tensor info")? };
        if tinfo.is_null() {
            return Ok((Vec::new(), 0));
        }
        let mut elem_type: c_int = 0;
        unsafe { self.check((self.tensor_elem_type)(tinfo, &mut elem_type), "tensor elem type")? };
        let mut ndim: usize = 0;
        unsafe { self.check((self.dims_count)(tinfo, &mut ndim), "tensor dims count")? };
        let mut dims = vec![0i64; ndim];
        if ndim > 0 {
            unsafe { self.check((self.get_dims)(tinfo, dims.as_mut_ptr(), ndim), "tensor dims")? };
        }
        Ok((dims, elem_type))
    }
}

fn f32_to_f16(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mant = bits & 0x007f_ffff;
    if exp <= 0 {
        if exp < -10 {
            return sign;
        }
        let m = (mant | 0x0080_0000) >> (1 - exp);
        return sign | ((m + 0x1000) >> 13) as u16;
    }
    if exp >= 31 {
        if ((bits >> 23) & 0xff) == 0xff && mant != 0 {
            return sign | 0x7e00 | ((mant >> 13) as u16);
        }
        return sign | 0x7c00;
    }
    let rounded = mant + 0x1000;
    if (rounded & 0x0080_0000) != 0 {
        sign | (((exp + 1) as u16) << 10)
    } else {
        sign | ((exp as u16) << 10) | ((rounded >> 13) as u16)
    }
}

fn f16_to_f32(h: u16) -> f32 {
    let sign = u32::from(h & 0x8000) << 16;
    let exp = u32::from((h >> 10) & 0x1f);
    let mant = u32::from(h & 0x03ff);
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127 - 14;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        sign | ((exp + 127 - 15) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

type TensorData = (Vec<f32>, Vec<i64>);

enum Head {
    Detr { logits: CString, boxes: CString },
    Yolo { output: CString },
}

pub struct Net {
    api: OrtFns,
    env: *mut c_void,
    session: *mut c_void,
    mem_info: *mut c_void,
    input: CString,
    half: bool,
    width: u32,
    height: u32,
    dynamic_hw: bool,
    head: Head,
    spec: Spec,
}

impl Drop for Net {
    fn drop(&mut self) {
        unsafe {
            if !self.session.is_null() {
                (self.api.release_session)(self.session);
            }
            if !self.mem_info.is_null() {
                (self.api.release_mem_info)(self.mem_info);
            }
            if !self.env.is_null() {
                (self.api.release_env)(self.env);
            }
        }
    }
}

#[cfg(windows)]
fn encode_model_path(path: &Path) -> Result<Vec<u16>, String> {
    use std::os::windows::ffi::OsStrExt;
    Ok(path.as_os_str().encode_wide().chain(Some(0)).collect())
}

#[cfg(unix)]
fn encode_model_path(path: &Path) -> Result<CString, String> {
    CString::new(path.to_string_lossy().as_bytes()).map_err(|_| "invalid model path".into())
}

impl Net {
    pub fn load(path: &Path, spec: Spec, _device: Device) -> Result<Self, String> {
        let api = load_ort()?;
        let model_os = encode_model_path(path)?;
        let log_id = CString::new("cua-mcp").unwrap();

        let mut env: *mut c_void = std::ptr::null_mut();
        unsafe { api.check((api.create_env)(ORT_LOGGING_LEVEL_ERROR, log_id.as_ptr(), &mut env), "ort env")? };

        let mut opts: *mut c_void = std::ptr::null_mut();
        let res = (|| -> Result<Self, String> {
            unsafe {
                api.check((api.create_session_options)(&mut opts), "ort session options")?;
                let _ = api.check((api.set_intra_threads)(opts, THREADS), "intra threads");
                let _ = api.check((api.set_inter_threads)(opts, 1), "inter threads");
                let _ = api.check((api.set_graph_opt)(opts, ORT_ENABLE_ALL), "graph opt");
            }
            let mut session: *mut c_void = std::ptr::null_mut();
            unsafe {
                api.check(
                    (api.create_session)(env, model_os.as_ptr(), opts, &mut session),
                    &format!("load {}", path.display()),
                )?;
            }

            let mut mem_info: *mut c_void = std::ptr::null_mut();
            if let Err(e) = unsafe { api.check((api.create_cpu_mem_info)(ORT_ARENA_ALLOCATOR, ORT_MEM_TYPE_DEFAULT, &mut mem_info), "cpu mem info") } {
                unsafe { (api.release_session)(session) };
                return Err(e);
            }

            let mut alloc: *mut c_void = std::ptr::null_mut();
            let init = (|| -> Result<(CString, bool, u32, u32, bool, Head), String> {
                unsafe { api.check((api.default_allocator)(&mut alloc), "default allocator")? };
                let mut n_in = 0usize;
                unsafe { api.check((api.input_count)(session, &mut n_in), "input count")? };
                let mut chosen_in: Option<(String, Vec<i64>, bool)> = None;
                for i in 0..n_in {
                    let mut raw_name: *mut c_char = std::ptr::null_mut();
                    unsafe { api.check((api.input_name)(session, i, alloc, &mut raw_name), "input name")? };
                    let name = unsafe { CStr::from_ptr(raw_name).to_string_lossy().into_owned() };
                    unsafe {
                        let _ = api.check((api.allocator_free)(alloc, raw_name.cast()), "free input name");
                    };
                    if spec.input.is_empty() || spec.input == name {
                        let mut ti: *mut c_void = std::ptr::null_mut();
                        unsafe { api.check((api.input_type_info)(session, i, &mut ti), "input type info")? };
                        let shape_res = unsafe { api.tensor_shape_and_type(ti) };
                        unsafe { (api.release_type_info)(ti) };
                        let (dims, etype) = shape_res?;
                        chosen_in = Some((name, dims, etype == ONNX_FLOAT16));
                        break;
                    }
                }
                let (input_name, dims, half) = chosen_in.ok_or("the model has no image input")?;
                let side = |i: usize, fallback: u32| dims.get(i).copied().filter(|v| *v > 0).map_or(fallback, |v| v as u32);
                let (height, width) = (side(2, spec.size[1]), side(3, spec.size[0]));
                let dynamic_hw = dims.len() == 4 && dims[2] <= 0 && dims[3] <= 0;

                let mut n_out = 0usize;
                unsafe { api.check((api.output_count)(session, &mut n_out), "output count")? };
                let mut outputs = Vec::with_capacity(n_out);
                for i in 0..n_out {
                    let mut raw_name: *mut c_char = std::ptr::null_mut();
                    unsafe { api.check((api.output_name)(session, i, alloc, &mut raw_name), "output name")? };
                    let name = unsafe { CStr::from_ptr(raw_name).to_string_lossy().into_owned() };
                    unsafe {
                        let _ = api.check((api.allocator_free)(alloc, raw_name.cast()), "free output name");
                    };
                    let mut ti: *mut c_void = std::ptr::null_mut();
                    unsafe { api.check((api.output_type_info)(session, i, &mut ti), "output type info")? };
                    let shape_res = unsafe { api.tensor_shape_and_type(ti) };
                    unsafe { (api.release_type_info)(ti) };
                    let (odims, _) = shape_res?;
                    outputs.push((name, odims));
                }

                let head = if spec.format.eq_ignore_ascii_case("yolo")
                    || (spec.format.eq_ignore_ascii_case("auto") && outputs.len() == 1 && outputs[0].1.len() == 3)
                {
                    let out_name = if !spec.boxes.is_empty() {
                        spec.boxes.clone()
                    } else {
                        outputs.first().ok_or("the model has no outputs")?.0.clone()
                    };
                    Head::Yolo { output: CString::new(out_name).map_err(|_| "invalid output name")? }
                } else {
                    let (logits, boxes) = pick_outputs(&outputs, &spec)?;
                    Head::Detr {
                        logits: CString::new(logits).map_err(|_| "invalid logits name")?,
                        boxes: CString::new(boxes).map_err(|_| "invalid boxes name")?,
                    }
                };
                let input_c = CString::new(input_name).map_err(|_| "invalid input name")?;
                Ok((input_c, half, width, height, dynamic_hw, head))
            })();
            match init {
                Ok((input, half, width, height, dynamic_hw, head)) => {
                    Ok(Net { api, env, session, mem_info, input, half, width, height, dynamic_hw, head, spec })
                }
                Err(e) => {
                    unsafe {
                        (api.release_session)(session);
                        (api.release_mem_info)(mem_info);
                    }
                    Err(e)
                }
            }
        })();

        unsafe {
            if !opts.is_null() {
                (api.release_session_options)(opts);
            }
            if res.is_err() && !env.is_null() {
                (api.release_env)(env);
            }
        }
        res
    }

    pub fn device(&self) -> &'static str {
        "cpu"
    }

    pub fn detect(&self, f: &Frame) -> Result<Vec<Detection>, String> {
        let tiles = tile_regions(f.width, f.height, [self.width, self.height], self.dynamic_hw, self.spec.letterbox);
        if tiles.len() == 1 {
            return self.detect_region(f, tiles[0]);
        }
        let mut merged = Vec::new();
        for tile in tiles {
            merged.extend(self.detect_region(f, tile)?);
        }
        Ok(merge_tile_detections(merged, 400))
    }

    fn detect_region(&self, f: &Frame, r: Region) -> Result<Vec<Detection>, String> {
        let stride = self.spec.max_stride();
        let (w, h) = model_input_with_stride(r.w, r.h, [self.width, self.height], self.dynamic_hw, self.spec.letterbox, stride);
        let (data, lb) = if self.spec.letterbox {
            let (d, l) = preprocess_letterbox(f, r, w, h, self.spec.mean, self.spec.std);
            (d, Some(l))
        } else {
            (preprocess(f, r, w, h, self.spec.mean, self.spec.std), None)
        };
        let shape = [1i64, 3, i64::from(h), i64::from(w)];
        match &self.head {
            Head::Detr { logits, boxes } => {
                let outs = self.run_raw(&data, &shape, &[logits.as_ptr(), boxes.as_ptr()])?;
                Ok(decode(&outs[0].0, &outs[1].0, r, &self.spec))
            }
            Head::Yolo { output } => {
                let outs = self.run_raw(&data, &shape, &[output.as_ptr()])?;
                Ok(decode_yolo(&outs[0].0, &outs[0].1, r, w, h, lb, &self.spec))
            }
        }
    }

    fn run_raw(&self, data: &[f32], shape: &[i64; 4], out_names: &[*const c_char]) -> Result<Vec<TensorData>, String> {
        let mut f16_buf: Vec<u16>;
        let mut f32_buf: Vec<f32>;
        let (ptr, bytes, etype) = if self.half {
            f16_buf = data.iter().copied().map(f32_to_f16).collect();
            (f16_buf.as_mut_ptr().cast::<c_void>(), f16_buf.len() * 2, ONNX_FLOAT16)
        } else {
            f32_buf = data.to_vec();
            (f32_buf.as_mut_ptr().cast::<c_void>(), f32_buf.len() * 4, ONNX_FLOAT)
        };
        let mut in_val: *mut c_void = std::ptr::null_mut();
        unsafe {
            self.api.check(
                (self.api.create_tensor_with_data)(self.mem_info, ptr, bytes, shape.as_ptr(), shape.len(), etype, &mut in_val),
                "create input tensor",
            )?;
        }
        let in_names = [self.input.as_ptr()];
        let in_vals = [in_val as *const c_void];
        let mut out_vals = vec![std::ptr::null_mut::<c_void>(); out_names.len()];
        let run_res = unsafe {
            self.api.check(
                (self.api.run)(
                    self.session,
                    std::ptr::null(),
                    in_names.as_ptr(),
                    in_vals.as_ptr(),
                    1,
                    out_names.as_ptr(),
                    out_names.len(),
                    out_vals.as_mut_ptr(),
                ),
                "ort run",
            )
        };
        unsafe { (self.api.release_value)(in_val) };
        if let Err(e) = run_res {
            for v in out_vals {
                if !v.is_null() {
                    unsafe { (self.api.release_value)(v) };
                }
            }
            return Err(e);
        }
        let mut results = Vec::with_capacity(out_vals.len());
        let mut read_err: Option<String> = None;
        for &ov in &out_vals {
            if read_err.is_none() {
                match self.read_value(ov) {
                    Ok(pair) => results.push(pair),
                    Err(e) => read_err = Some(e),
                }
            }
            if !ov.is_null() {
                unsafe { (self.api.release_value)(ov) };
            }
        }
        if let Some(e) = read_err {
            return Err(e);
        }
        Ok(results)
    }

    fn read_value(&self, val: *mut c_void) -> Result<TensorData, String> {
        let mut tinfo: *mut c_void = std::ptr::null_mut();
        unsafe { self.api.check((self.api.tensor_type_and_shape)(val, &mut tinfo), "output shape")? };
        let parsed = (|| -> Result<(Vec<i64>, c_int), String> {
            let mut etype: c_int = 0;
            let mut ndim: usize = 0;
            unsafe {
                self.api.check((self.api.tensor_elem_type)(tinfo, &mut etype), "output elem type")?;
                self.api.check((self.api.dims_count)(tinfo, &mut ndim), "output dims count")?;
            }
            let mut dims = vec![0i64; ndim];
            if ndim > 0 {
                unsafe { self.api.check((self.api.get_dims)(tinfo, dims.as_mut_ptr(), ndim), "output dims")? };
            }
            Ok((dims, etype))
        })();
        unsafe { (self.api.release_tensor_info)(tinfo) };
        let (dims, etype) = parsed?;
        let count: usize = dims.iter().try_fold(1usize, |acc, &d| usize::try_from(d).ok().and_then(|u| acc.checked_mul(u))).unwrap_or(0);
        let mut raw_ptr: *mut c_void = std::ptr::null_mut();
        unsafe { self.api.check((self.api.get_tensor_data)(val, &mut raw_ptr), "output data")? };
        if raw_ptr.is_null() || count == 0 {
            return Ok((Vec::new(), dims));
        }
        let values = match etype {
            ONNX_FLOAT => unsafe { std::slice::from_raw_parts(raw_ptr.cast::<f32>(), count).to_vec() },
            ONNX_FLOAT16 => unsafe { std::slice::from_raw_parts(raw_ptr.cast::<u16>(), count).iter().copied().map(f16_to_f32).collect() },
            other => return Err(format!("unsupported ONNX output element type {other}")),
        };
        Ok((values, dims))
    }
}
