//! GPU temperatures from the graphics drivers' own libraries, beyond the one temperature WDDM
//! reports to Windows: NVIDIA's NVAPI (hot spot, memory junction), Intel's Graphics Control Library
//! (GPU and graphics memory) and AMD's Display Library (edge, hot spot, memory). Each ships with its
//! driver in System32 and is loaded from there at run time: nothing to install, no administrator
//! rights, and a GPU whose driver lacks it has no such reading. Before these, HWiNFO was the only
//! source of the hot spot and memory temperatures on Windows.
//!
//! The decoding is pure and tested on every host; the calls are Windows only. NVAPI's thermal
//! sensor call is undocumented: its id, layout, slots and 1/256 °C scale are the ones
//! LibreHardwareMonitor established. The AMD path follows AMD's ADL headers and has not run on an
//! AMD GPU here.

use super::GpuTempKind;

pub const NVAPI: &str = "NVAPI";
pub const IGCL: &str = "IGCL";
pub const ADL: &str = "ADL";

/// A temperature worth showing: above 0 and at most 150 °C (an unused slot reads 0, a wrong one
/// 255).
pub fn plausible(c: f32) -> bool {
    c.is_finite() && c > 0.0 && c <= 150.0
}

/// Whose library speaks for a GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vendor {
    Nvidia,
    Intel,
    Amd,
}

/// The maker of a GPU by the name Windows gives it; `None` for others (the Basic Render Driver).
pub fn vendor(name: &str) -> Option<Vendor> {
    let n = name.to_ascii_lowercase();
    if n.contains("nvidia") || n.contains("geforce") || n.contains("quadro") {
        Some(Vendor::Nvidia)
    } else if n.contains("intel") {
        Some(Vendor::Intel)
    } else if n.contains("amd") || n.contains("radeon") {
        Some(Vendor::Amd)
    } else {
        None
    }
}

/// NVAPI's thermal-sensor slots of a GPU as (hot spot, memory junction), by its name: RTX 50 and
/// Blackwell have no hot spot there and the memory junction in slot 2, RTX 40 has it in slot 7,
/// and older GPUs in slot 9 (only GDDR6X boards fill it).
pub fn nv_slots(name: &str) -> (Option<usize>, usize) {
    let n = name.to_ascii_lowercase();
    if n.contains("geforce rtx 50") || n.contains("blackwell") {
        (None, 2)
    } else if n.contains("geforce rtx 40") {
        (Some(1), 7)
    } else {
        (Some(1), 9)
    }
}

/// The sensors a GPU has, as NVAPI wants them asked for: probing one bit at a time from bit 0,
/// every bit below the first one the call refuses.
pub fn nv_mask(mut accepts: impl FnMut(u32) -> bool) -> u32 {
    for bit in 0..32 {
        if !accepts(1u32 << bit) {
            return (1u32 << bit) - 1;
        }
    }
    u32::MAX
}

/// The hot spot and memory junction among NVAPI's sensor values (1/256 °C), asked with `mask`.
pub fn nv_readings(name: &str, raw: &[i32; 32], mask: u32) -> Vec<(GpuTempKind, f32)> {
    let (hot, junction) = nv_slots(name);
    let at = |i: usize| (mask & (1u32 << i) != 0).then(|| raw[i] as f32 / 256.0).filter(|c| plausible(*c));
    let mut out = Vec::new();
    if let Some(c) = hot.and_then(at) {
        out.push((GpuTempKind::HotSpot, c));
    }
    if let Some(c) = at(junction) {
        out.push((GpuTempKind::MemoryJunction, c));
    }
    out
}

/// What an IGCL temperature sensor measures, by its `ctl_temp_sensors_t`: the GPU (1, the hottest
/// of its sensors) and the graphics memory (2). The device-wide maximum (0) repeats one of them and
/// the minimum sensors (3 to 5) are not readings to show.
pub fn igcl_kind(ty: i32) -> Option<GpuTempKind> {
    match ty {
        1 => Some(GpuTempKind::Gpu),
        2 => Some(GpuTempKind::Memory),
        _ => None,
    }
}

/// `ADL_PMLOG_SENSORS` indices of the temperatures (°C).
pub const ADL_EDGE: usize = 8;
pub const ADL_MEM: usize = 9;
pub const ADL_HOTSPOT: usize = 27;
pub const ADL_GFX: usize = 28;

/// The temperatures among ADL's performance-log sensors, each (supported, value) by index: the
/// edge (else the graphics block) as the GPU's, the hot spot and the memory.
pub fn adl_readings(sensors: &[(i32, i32)]) -> Vec<(GpuTempKind, f32)> {
    let at = |i: usize| sensors.get(i).filter(|s| s.0 != 0).map(|s| s.1 as f32).filter(|c| plausible(*c));
    let mut out = Vec::new();
    if let Some(c) = at(ADL_EDGE).or_else(|| at(ADL_GFX)) {
        out.push((GpuTempKind::Gpu, c));
    }
    if let Some(c) = at(ADL_HOTSPOT) {
        out.push((GpuTempKind::HotSpot, c));
    }
    if let Some(c) = at(ADL_MEM) {
        out.push((GpuTempKind::Memory, c));
    }
    out
}

/// An ADL adapter entry of an AMD GPU, by its UDID (ADL's own vendor field is not reliable).
pub fn adl_is_amd(udid: &str) -> bool {
    udid.to_ascii_uppercase().contains("PCI_VEN_1002")
}

/// A temperature as the collector offers it: what it measures, °C and the library.
pub type Reading = (GpuTempKind, f32, &'static str);

#[cfg(windows)]
pub use sys::Sensors;

#[cfg(windows)]
mod sys {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};
    use windows::core::{PCSTR, PCWSTR};
    use windows::Win32::Foundation::{HMODULE, LUID};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};

    /// How long after a library failed to load (or a call failed, or it found no sensor) it is
    /// tried again; doubled after each failure in a row, up to [`RETRY_MAX`].
    const RETRY: Duration = Duration::from_secs(60);
    const RETRY_MAX: Duration = Duration::from_secs(30 * 60);

    fn library(name: &str) -> Option<HMODULE> {
        let w: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // System32 only: a copy beside TMOP or in the current folder is never loaded.
        // SAFETY: a valid wide string and no reserved handle.
        unsafe { LoadLibraryExW(PCWSTR(w.as_ptr()), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()
    }

    /// The export `name` (NUL-terminated) of `lib` as a function pointer of type `F`.
    ///
    /// # Safety
    /// `F` must be the export's signature.
    unsafe fn sym<F: Copy>(lib: HMODULE, name: &[u8]) -> Option<F> {
        debug_assert_eq!(name.last(), Some(&0));
        let p = GetProcAddress(lib, PCSTR(name.as_ptr()))?;
        Some(std::mem::transmute_copy(&p))
    }

    fn u32_at(b: &[u8], o: usize) -> u32 {
        b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().unwrap_or_default()))
    }

    fn i32_at(b: &[u8], o: usize) -> i32 {
        u32_at(b, o) as i32
    }

    /// A library loaded on first use, and again after a backoff when loading or a call failed.
    struct Lib<T> {
        next_try: Option<Instant>,
        fails: u32,
        lib: Option<T>,
    }

    impl<T> Lib<T> {
        const fn new() -> Self {
            Lib { next_try: None, fails: 0, lib: None }
        }

        fn failed(&mut self) {
            self.lib = None;
            let wait = RETRY.saturating_mul(1 << self.fails.min(5)).min(RETRY_MAX);
            self.fails = self.fails.saturating_add(1);
            self.next_try = Some(Instant::now() + wait);
        }

        /// Reads through the library; a failed call closes it, to be loaded again later.
        fn read(&mut self, load: impl FnOnce() -> Option<T>, read: impl FnOnce(&mut T) -> Option<Vec<(GpuTempKind, f32)>>, source: &'static str) -> Vec<Reading> {
            if self.lib.is_none() && self.next_try.is_none_or(|t| Instant::now() >= t) {
                self.lib = load();
                if self.lib.is_none() {
                    self.failed();
                }
            }
            let Some(lib) = self.lib.as_mut() else { return Vec::new() };
            match read(lib) {
                Some(r) => {
                    self.fails = 0;
                    r.into_iter().map(|(k, c)| (k, c, source)).collect()
                }
                None => {
                    self.failed();
                    Vec::new()
                }
            }
        }
    }

    /// One of each library per process, whichever collector asks: a library's state is the
    /// process's (IGCL's close and ADL's destroy end it for every user), so calls never overlap.
    static NV: Mutex<Lib<NvApi>> = Mutex::new(Lib::new());
    static IGCL_LIB: Mutex<Lib<Igcl>> = Mutex::new(Lib::new());
    static ADL_LIB: Mutex<Lib<Adl>> = Mutex::new(Lib::new());

    fn lock<T>(m: &'static Mutex<Lib<T>>) -> MutexGuard<'static, Lib<T>> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The GPUs' driver libraries, each loaded when a GPU of its maker is first asked about and
    /// shared by the whole process.
    #[derive(Default)]
    pub struct Sensors {
        _shared: (),
    }

    impl Sensors {
        /// The temperatures the driver library of the GPU with LUID (`high`, `low`) and this name
        /// reports. Asked only of a GPU that is awake (see `common::wddm_poll`).
        pub fn read(&mut self, (high, low): (i32, u32), name: &str) -> Vec<Reading> {
            match vendor(name) {
                Some(Vendor::Nvidia) => lock(&NV).read(NvApi::load, |n| n.read((high, low), name), NVAPI),
                Some(Vendor::Intel) => lock(&IGCL_LIB).read(Igcl::load, |g| g.read((high, low)), IGCL),
                Some(Vendor::Amd) => match adapter_address(high, low) {
                    Some(addr) => lock(&ADL_LIB).read(Adl::load, |a| a.read(addr), ADL),
                    None => Vec::new(),
                },
                None => Vec::new(),
            }
        }
    }

    // ------------------------------------------------------------------ NVIDIA: NVAPI

    type NvHandle = *mut c_void;

    /// `NV_LOGICAL_GPU_DATA_V1` (568 bytes).
    #[repr(C)]
    struct NvLogicalGpuData {
        version: u32,
        os_adapter_id: *mut c_void,
        physical_count: u32,
        physical: [NvHandle; 64],
        reserved: [u32; 8],
    }

    /// The undocumented thermal-sensor block (168 bytes), version 2.
    #[repr(C)]
    struct NvThermalSensors {
        version: u32,
        mask: u32,
        reserved: [i32; 8],
        temps: [i32; 32],
    }

    const NV_LOGICAL_GPU_DATA_VER1: u32 = std::mem::size_of::<NvLogicalGpuData>() as u32 | (1 << 16);
    const NV_THERMAL_SENSORS_VER2: u32 = std::mem::size_of::<NvThermalSensors>() as u32 | (2 << 16);

    impl NvThermalSensors {
        fn asking(mask: u32) -> Self {
            NvThermalSensors { version: NV_THERMAL_SENSORS_VER2, mask, reserved: [0; 8], temps: [0; 32] }
        }
    }

    type NvSensorsFn = unsafe extern "C" fn(NvHandle, *mut NvThermalSensors) -> i32;

    struct NvApi {
        sensors: NvSensorsFn,
        /// Each GPU: its LUID, handle and the mask of the sensors it has.
        gpus: Vec<((i32, u32), NvHandle, u32)>,
    }

    // SAFETY: NVAPI's GPU handles are the process's, valid from any thread; the one `NvApi` is
    // only used under the `NV` lock.
    unsafe impl Send for NvApi {}

    impl NvApi {
        fn load() -> Option<NvApi> {
            let lib = library("nvapi64.dll")?;
            // SAFETY: the ids and signatures are NVAPI's (nvapi_interface.h; the thermal sensors
            // as LibreHardwareMonitor uses them); every out-pointer is a valid local of the size
            // the call writes.
            unsafe {
                let query: unsafe extern "C" fn(u32) -> *mut c_void = sym(lib, b"nvapi_QueryInterface\0")?;
                let f = |id: u32| {
                    let p = query(id);
                    (!p.is_null()).then_some(p)
                };
                let initialize: unsafe extern "C" fn() -> i32 = std::mem::transmute(f(0x0150_E828)?);
                if initialize() != 0 {
                    return None;
                }
                let enum_physical: unsafe extern "C" fn(*mut NvHandle, *mut u32) -> i32 = std::mem::transmute(f(0xE5AC_921F)?);
                let sensors: NvSensorsFn = std::mem::transmute(f(0x65FE_3AAD)?);
                let to_logical: Option<unsafe extern "C" fn(NvHandle, *mut NvHandle) -> i32> = f(0xADD6_04D1).map(|p| std::mem::transmute(p));
                let logical_info: Option<unsafe extern "C" fn(NvHandle, *mut NvLogicalGpuData) -> i32> = f(0x842B_066E).map(|p| std::mem::transmute(p));
                let adapter_id: Option<unsafe extern "C" fn(NvHandle, *mut c_void) -> i32> = f(0x0FF0_7FDE).map(|p| std::mem::transmute(p));
                let mut handles: [NvHandle; 64] = [null_mut(); 64];
                let mut n = 0u32;
                if enum_physical(handles.as_mut_ptr(), &mut n) != 0 {
                    return None;
                }
                let mut gpus = Vec::new();
                for &h in handles.iter().take((n as usize).min(64)) {
                    let mut luid = LUID::default();
                    let luid_ptr: *mut c_void = (&mut luid as *mut LUID).cast();
                    // The LUID through the logical GPU (R421 and later), else the older call.
                    let mut found = false;
                    if let (Some(to_logical), Some(logical_info)) = (to_logical, logical_info) {
                        let mut logical = null_mut();
                        if to_logical(h, &mut logical) == 0 {
                            let mut d = NvLogicalGpuData { version: NV_LOGICAL_GPU_DATA_VER1, os_adapter_id: luid_ptr, physical_count: 0, physical: [null_mut(); 64], reserved: [0; 8] };
                            found = logical_info(logical, &mut d) == 0;
                        }
                    }
                    if !found {
                        found = adapter_id.is_some_and(|f| f(h, luid_ptr) == 0);
                    }
                    if !found {
                        continue;
                    }
                    let mask = nv_mask(|m| sensors(h, &mut NvThermalSensors::asking(m)) == 0);
                    if mask != 0 {
                        gpus.push(((luid.HighPart, luid.LowPart), h, mask));
                    }
                }
                (!gpus.is_empty()).then_some(NvApi { sensors, gpus })
            }
        }

        /// `None` when the call fails (a driver reset invalidates the handles).
        fn read(&self, luid: (i32, u32), name: &str) -> Option<Vec<(GpuTempKind, f32)>> {
            let Some(&(_, h, mask)) = self.gpus.iter().find(|g| g.0 == luid) else { return Some(Vec::new()) };
            let mut s = NvThermalSensors::asking(mask);
            // SAFETY: a handle NVAPI listed and a block of the version it was probed with.
            (unsafe { (self.sensors)(h, &mut s) } == 0).then(|| nv_readings(name, &s.temps, mask))
        }
    }

    // ------------------------------------------------------------------ Intel: IGCL

    type CtlHandle = *mut c_void;

    /// `ctl_init_args_t` (36 bytes).
    #[repr(C)]
    struct CtlInitArgs {
        size: u32,
        version: u8,
        app_version: u32,
        flags: u32,
        supported_version: u32,
        app_uid: [u32; 4],
    }

    /// `ctl_temp_properties_t` (24 bytes).
    #[repr(C)]
    struct CtlTempProperties {
        size: u32,
        version: u8,
        ty: i32,
        max: f64,
    }

    /// `CTL_MAKE_VERSION(1, 1)`.
    const CTL_IMPL_VERSION: u32 = (1 << 16) | 1;
    /// Level Zero, which the telemetry calls usually need.
    const CTL_INIT_FLAG_USE_LEVEL_ZERO: u32 = 1;
    /// `ctl_device_adapter_properties_t` is 320 bytes; the buffer has room to spare.
    const CTL_PROPS_SIZE: u32 = 320;
    const CTL_DEVICE_TYPE_GRAPHICS: i32 = 1;

    type CtlEnumFn = unsafe extern "C" fn(CtlHandle, *mut u32, *mut CtlHandle) -> u32;
    /// A GPU's LUID and its temperature sensors.
    type CtlGpu = ((i32, u32), Vec<(GpuTempKind, CtlHandle)>);

    struct Igcl {
        api: CtlHandle,
        close: unsafe extern "C" fn(CtlHandle) -> u32,
        state: unsafe extern "C" fn(CtlHandle, *mut f64) -> u32,
        /// Each GPU by LUID with its sensors.
        gpus: Vec<CtlGpu>,
    }

    // SAFETY: IGCL's handles are not tied to the thread that opened them; the one `Igcl` is only
    // used (and closed) under the `IGCL_LIB` lock.
    unsafe impl Send for Igcl {}

    /// The handles an IGCL enumeration call lists (count first, then the handles).
    unsafe fn ctl_list(f: CtlEnumFn, of: CtlHandle) -> Vec<CtlHandle> {
        let mut n = 0u32;
        if f(of, &mut n, null_mut()) != 0 || n == 0 {
            return Vec::new();
        }
        let mut v = vec![null_mut(); n as usize];
        if f(of, &mut n, v.as_mut_ptr()) != 0 {
            return Vec::new();
        }
        v.truncate(n as usize);
        v
    }

    impl Igcl {
        fn load() -> Option<Igcl> {
            let lib = library("ControlLib.dll")?;
            // SAFETY: the signatures and layouts are igcl_api.h's; every out-pointer is a valid
            // local of at least the size the call writes.
            unsafe {
                let init: unsafe extern "C" fn(*mut CtlInitArgs, *mut CtlHandle) -> u32 = sym(lib, b"ctlInit\0")?;
                let close: unsafe extern "C" fn(CtlHandle) -> u32 = sym(lib, b"ctlClose\0")?;
                let devices: CtlEnumFn = sym(lib, b"ctlEnumerateDevices\0")?;
                let properties: unsafe extern "C" fn(CtlHandle, *mut u8) -> u32 = sym(lib, b"ctlGetDeviceProperties\0")?;
                let temps: CtlEnumFn = sym(lib, b"ctlEnumTemperatureSensors\0")?;
                let temp_properties: unsafe extern "C" fn(CtlHandle, *mut CtlTempProperties) -> u32 = sym(lib, b"ctlTemperatureGetProperties\0")?;
                let state: unsafe extern "C" fn(CtlHandle, *mut f64) -> u32 = sym(lib, b"ctlTemperatureGetState\0")?;
                // With Level Zero first; without it where its loader is missing.
                let mut api: CtlHandle = null_mut();
                let opened = [CTL_INIT_FLAG_USE_LEVEL_ZERO, 0].into_iter().any(|flags| {
                    let mut args = CtlInitArgs { size: std::mem::size_of::<CtlInitArgs>() as u32, version: 0, app_version: CTL_IMPL_VERSION, flags, supported_version: 0, app_uid: [0; 4] };
                    init(&mut args, &mut api) == 0 && !api.is_null()
                });
                if !opened {
                    return None;
                }
                let mut gpus = Vec::new();
                for dev in ctl_list(devices, api) {
                    let mut luid = LUID::default();
                    let mut buf = [0u64; 128];
                    let b = buf.as_mut_ptr().cast::<u8>();
                    b.cast::<u32>().write(CTL_PROPS_SIZE);
                    b.add(4).write(2);
                    b.add(8).cast::<*mut c_void>().write((&mut luid as *mut LUID).cast());
                    b.add(16).cast::<u32>().write(std::mem::size_of::<LUID>() as u32);
                    if properties(dev, b) != 0 {
                        continue;
                    }
                    let bytes = std::slice::from_raw_parts(b, 1024);
                    if i32_at(bytes, 20) != CTL_DEVICE_TYPE_GRAPHICS {
                        continue;
                    }
                    let mut sensors: Vec<(GpuTempKind, CtlHandle)> = Vec::new();
                    for t in ctl_list(temps, dev) {
                        let mut p = CtlTempProperties { size: std::mem::size_of::<CtlTempProperties>() as u32, version: 0, ty: -1, max: 0.0 };
                        if temp_properties(t, &mut p) != 0 {
                            continue;
                        }
                        if let Some(kind) = igcl_kind(p.ty).filter(|k| !sensors.iter().any(|s| s.0 == *k)) {
                            sensors.push((kind, t));
                        }
                    }
                    if !sensors.is_empty() {
                        gpus.push(((luid.HighPart, luid.LowPart), sensors));
                    }
                }
                if gpus.is_empty() {
                    close(api);
                    return None;
                }
                Some(Igcl { api, close, state, gpus })
            }
        }

        /// `None` when every sensor of the GPU failed.
        fn read(&self, luid: (i32, u32)) -> Option<Vec<(GpuTempKind, f32)>> {
            let Some((_, sensors)) = self.gpus.iter().find(|g| g.0 == luid) else { return Some(Vec::new()) };
            let mut out = Vec::new();
            let mut answered = false;
            for &(kind, h) in sensors {
                let mut c = 0.0f64;
                // SAFETY: a sensor handle IGCL listed and a valid out-pointer.
                if unsafe { (self.state)(h, &mut c) } == 0 {
                    answered = true;
                    if plausible(c as f32) {
                        out.push((kind, c as f32));
                    }
                }
            }
            answered.then_some(out)
        }
    }

    impl Drop for Igcl {
        fn drop(&mut self) {
            // SAFETY: the handle ctlInit returned, closed once.
            unsafe {
                (self.close)(self.api);
            }
        }
    }

    // ------------------------------------------------------------------ AMD: ADL

    type AdlContext = *mut c_void;
    /// `AdapterInfo` on Windows.
    const ADL_ADAPTER_INFO_SIZE: usize = 1572;
    /// `ADLPMLogDataOutput`: a size and 256 (supported, value) pairs; the buffer has room to spare.
    const ADL_PMLOG_SENSORS: usize = 256;
    const ADL_PMLOG_BUF: usize = 8192;

    /// ADL's allocator callback: memory from the process heap, never freed by ADL for the calls
    /// made here.
    extern "system" fn adl_alloc(size: i32) -> *mut c_void {
        use windows::Win32::System::Memory::{GetProcessHeap, HeapAlloc, HEAP_ZERO_MEMORY};
        // SAFETY: the process heap and a non-negative size.
        unsafe { GetProcessHeap().map_or(null_mut(), |h| HeapAlloc(h, HEAP_ZERO_MEMORY, size.max(1) as usize)) }
    }

    struct Adl {
        ctx: AdlContext,
        destroy: unsafe extern "system" fn(AdlContext) -> i32,
        query: unsafe extern "system" fn(AdlContext, i32, *mut u8) -> i32,
        /// Each AMD GPU by PCI (bus, device, function) with its ADL adapter index.
        gpus: Vec<((u32, u32, u32), i32)>,
    }

    // SAFETY: an ADL2 context may be used from any thread, one call at a time; the one `Adl` is
    // only used (and destroyed) under the `ADL_LIB` lock.
    unsafe impl Send for Adl {}

    impl Adl {
        fn load() -> Option<Adl> {
            let lib = library("atiadlxx.dll")?;
            // SAFETY: the signatures and layouts are AMD's ADL SDK headers'; the buffers are at
            // least the size passed (or ADL's fixed structure) and zeroed.
            unsafe {
                let create: unsafe extern "system" fn(extern "system" fn(i32) -> *mut c_void, i32, *mut AdlContext) -> i32 = sym(lib, b"ADL2_Main_Control_Create\0")?;
                let destroy: unsafe extern "system" fn(AdlContext) -> i32 = sym(lib, b"ADL2_Main_Control_Destroy\0")?;
                let count: unsafe extern "system" fn(AdlContext, *mut i32) -> i32 = sym(lib, b"ADL2_Adapter_NumberOfAdapters_Get\0")?;
                let info: unsafe extern "system" fn(AdlContext, *mut u8, i32) -> i32 = sym(lib, b"ADL2_Adapter_AdapterInfo_Get\0")?;
                let query: unsafe extern "system" fn(AdlContext, i32, *mut u8) -> i32 = sym(lib, b"ADL2_New_QueryPMLogData_Get\0")?;
                let mut ctx: AdlContext = null_mut();
                if create(adl_alloc, 1, &mut ctx) != 0 || ctx.is_null() {
                    return None;
                }
                let mut n = 0i32;
                let n = if count(ctx, &mut n) == 0 { n.clamp(0, 256) as usize } else { 0 };
                let mut buf = vec![0u8; n * ADL_ADAPTER_INFO_SIZE];
                let mut gpus: Vec<((u32, u32, u32), i32)> = Vec::new();
                if n > 0 && info(ctx, buf.as_mut_ptr(), buf.len() as i32) == 0 {
                    for e in buf.chunks_exact(ADL_ADAPTER_INFO_SIZE) {
                        let udid = &e[8..264];
                        let udid = String::from_utf8_lossy(&udid[..udid.iter().position(|c| *c == 0).unwrap_or(udid.len())]);
                        let addr = (u32_at(e, 264), u32_at(e, 268), u32_at(e, 272));
                        // One GPU may have two adapter entries: the first stands for it.
                        if adl_is_amd(&udid) && !gpus.iter().any(|g| g.0 == addr) {
                            gpus.push((addr, i32_at(e, 4)));
                        }
                    }
                }
                if gpus.is_empty() {
                    destroy(ctx);
                    return None;
                }
                Some(Adl { ctx, destroy, query, gpus })
            }
        }

        fn read(&self, addr: (u32, u32, u32)) -> Option<Vec<(GpuTempKind, f32)>> {
            let Some(&(_, index)) = self.gpus.iter().find(|g| g.0 == addr) else { return Some(Vec::new()) };
            let mut buf = vec![0u8; ADL_PMLOG_BUF];
            // SAFETY: a zeroed buffer larger than ADLPMLogDataOutput.
            if unsafe { (self.query)(self.ctx, index, buf.as_mut_ptr()) } != 0 {
                return None;
            }
            let sensors: Vec<(i32, i32)> = (0..ADL_PMLOG_SENSORS).map(|k| (i32_at(&buf, 4 + k * 8), i32_at(&buf, 8 + k * 8))).collect();
            Some(adl_readings(&sensors))
        }
    }

    impl Drop for Adl {
        fn drop(&mut self) {
            // SAFETY: the context ADL created, destroyed once.
            unsafe {
                (self.destroy)(self.ctx);
            }
        }
    }

    /// The PCI (bus, device, function) of the GPU with this LUID, as its driver reports it to
    /// Windows; ADL names GPUs by these, not by LUID.
    fn adapter_address(high: i32, low: u32) -> Option<(u32, u32, u32)> {
        use windows::Wdk::Graphics::Direct3D::{
            D3DKMTCloseAdapter, D3DKMTOpenAdapterFromLuid, D3DKMTQueryAdapterInfo, D3DKMT_ADAPTERADDRESS, D3DKMT_CLOSEADAPTER, D3DKMT_OPENADAPTERFROMLUID, D3DKMT_QUERYADAPTERINFO, KMTQAITYPE_ADAPTERADDRESS,
        };
        let mut open = D3DKMT_OPENADAPTERFROMLUID { AdapterLuid: LUID { LowPart: low, HighPart: high }, hAdapter: 0 };
        // SAFETY: the windows crate's structures, valid locals, and the buffer's own size.
        unsafe {
            if D3DKMTOpenAdapterFromLuid(&mut open).is_err() {
                return None;
            }
            let mut a = D3DKMT_ADAPTERADDRESS::default();
            let mut q = D3DKMT_QUERYADAPTERINFO {
                hAdapter: open.hAdapter,
                Type: KMTQAITYPE_ADAPTERADDRESS,
                pPrivateDriverData: (&mut a as *mut D3DKMT_ADAPTERADDRESS).cast(),
                PrivateDriverDataSize: std::mem::size_of::<D3DKMT_ADAPTERADDRESS>() as u32,
            };
            let ok = D3DKMTQueryAdapterInfo(&mut q).is_ok();
            let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER { hAdapter: open.hAdapter });
            ok.then_some((a.BusNumber, a.DeviceNumber, a.FunctionNumber))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The layouts the libraries expect (sizes from their headers, as compiled for x64).
        #[test]
        fn layouts_match_the_headers() {
            assert_eq!(std::mem::size_of::<NvLogicalGpuData>(), 568);
            assert_eq!(NV_LOGICAL_GPU_DATA_VER1, 0x0001_0238);
            assert_eq!(std::mem::size_of::<NvThermalSensors>(), 168);
            assert_eq!(NV_THERMAL_SENSORS_VER2, 0x0002_00A8);
            assert_eq!(std::mem::size_of::<CtlInitArgs>(), 36);
            assert_eq!(std::mem::size_of::<CtlTempProperties>(), 24);
            assert_eq!(std::mem::offset_of!(CtlTempProperties, ty), 8);
            assert_eq!(std::mem::offset_of!(CtlInitArgs, app_uid), 20);
        }

        /// On this machine's GPUs: whatever the libraries report is plausible and labelled, and a
        /// GPU no library knows has no reading. Prints what it found.
        #[test]
        fn sensors_read_without_panicking() {
            let mut s = Sensors::default();
            for name in ["NVIDIA GeForce RTX 4060 Laptop GPU", "Intel(R) Iris(R) Xe Graphics", "AMD Radeon RX 7900 XTX", "Microsoft Basic Render Driver"] {
                let r = s.read((-1, 0xffff_fff0), name);
                assert!(r.is_empty(), "no GPU has this LUID: {r:?}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vendors_by_name() {
        assert_eq!(vendor("NVIDIA GeForce RTX 4060 Laptop GPU"), Some(Vendor::Nvidia));
        assert_eq!(vendor("Intel(R) Iris(R) Xe Graphics"), Some(Vendor::Intel));
        assert_eq!(vendor("Intel(R) Arc(TM) A770 Graphics"), Some(Vendor::Intel));
        assert_eq!(vendor("AMD Radeon RX 7900 XTX"), Some(Vendor::Amd));
        assert_eq!(vendor("AMD Radeon(TM) Graphics"), Some(Vendor::Amd));
        assert_eq!(vendor("Microsoft Basic Render Driver"), None);
    }

    #[test]
    fn nvapi_slots_and_mask() {
        assert_eq!(nv_slots("NVIDIA GeForce RTX 4060 Laptop GPU"), (Some(1), 7));
        assert_eq!(nv_slots("NVIDIA GeForce RTX 5070"), (None, 2));
        assert_eq!(nv_slots("NVIDIA RTX PRO 6000 Blackwell Workstation Edition"), (None, 2));
        assert_eq!(nv_slots("NVIDIA GeForce RTX 3080"), (Some(1), 9));
        // Bits 0 to 9 accepted, 10 refused: the mask is the ten below.
        assert_eq!(nv_mask(|m| m < 1 << 10), 0x3FF);
        assert_eq!(nv_mask(|_| false), 0);
        assert_eq!(nv_mask(|_| true), u32::MAX);
    }

    #[test]
    fn nvapi_readings_in_256ths() {
        let mut raw = [0i32; 32];
        raw[0] = 55 * 256;
        raw[1] = 68 * 256 + 128;
        raw[7] = 74 * 256;
        raw[9] = 255 * 256;
        let rtx40 = nv_readings("NVIDIA GeForce RTX 4080", &raw, 0x3FF);
        assert_eq!(rtx40, [(GpuTempKind::HotSpot, 68.5), (GpuTempKind::MemoryJunction, 74.0)]);
        // Older GPUs read slot 9: 255 °C is a wrong slot, not a reading.
        assert_eq!(nv_readings("NVIDIA GeForce RTX 3080", &raw, 0x3FF), [(GpuTempKind::HotSpot, 68.5)]);
        // A slot outside the mask is not read; an RTX 50 has no hot spot here.
        assert_eq!(nv_readings("NVIDIA GeForce RTX 4080", &raw, 0x3), [(GpuTempKind::HotSpot, 68.5)]);
        raw[2] = 80 * 256;
        assert_eq!(nv_readings("NVIDIA GeForce RTX 5090", &raw, 0x3FF), [(GpuTempKind::MemoryJunction, 80.0)]);
    }

    #[test]
    fn igcl_and_adl_sensors() {
        assert_eq!(igcl_kind(1), Some(GpuTempKind::Gpu));
        assert_eq!(igcl_kind(2), Some(GpuTempKind::Memory));
        assert_eq!(igcl_kind(0), None);
        assert_eq!(igcl_kind(4), None);
        let mut s = vec![(0, 0); 256];
        s[ADL_EDGE] = (1, 61);
        s[ADL_HOTSPOT] = (1, 78);
        s[ADL_MEM] = (0, 70); // not supported: no reading
        assert_eq!(adl_readings(&s), [(GpuTempKind::Gpu, 61.0), (GpuTempKind::HotSpot, 78.0)]);
        s[ADL_EDGE] = (0, 0);
        s[ADL_GFX] = (1, 59);
        s[ADL_MEM] = (1, 66);
        assert_eq!(adl_readings(&s), [(GpuTempKind::Gpu, 59.0), (GpuTempKind::HotSpot, 78.0), (GpuTempKind::Memory, 66.0)]);
        assert!(adl_readings(&[]).is_empty());
        assert!(adl_is_amd(r"PCI_VEN_1002&DEV_744C&SUBSYS_0E3B1002&REV_C8_4&2D0A5C0D&0&0019") && !adl_is_amd("PCI_VEN_10DE&DEV_2882"));
        assert!(plausible(0.5) && plausible(150.0) && !plausible(0.0) && !plausible(255.0) && !plausible(f32::NAN));
    }
}
