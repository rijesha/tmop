//! Intel Dynamic Tuning: the CPU package temperature, and the integrated graphics', from Intel's
//! Innovation Platform Framework service (`ipfsvc`), which Intel laptops of the last few years
//! install with their platform drivers. TMOP is an ordinary client of the service's public
//! interface, through `ipfcore.dll` from the service's own folder: no driver and no administrator
//! rights. Machines without it (desktops, AMD, Dynamic Tuning 8.x and older with `esifsvc`) are
//! left to PawnIO and HWiNFO.
//!
//! The interface is that of Intel's open-source DPTF headers (`ipf_core_iface.h`,
//! `esif_sdk_iface_app.h`, `esif_sdk_data.h`), used read-only: GET_TEMPERATURE (primitive 14, in
//! tenths of a kelvin). Connecting waits up to 14 s and a call can block, so the session runs on a
//! worker thread and the collector only reads its latest values. `TMOP_DISABLE_INTEL_DTT=1` keeps
//! TMOP from talking to the service. The decoding is pure and tested on every host.

/// °C from ESIF's deci-Kelvin; 0 °C (2732) is what an unpopulated thermistor reads, so it and
/// anything implausible are no reading.
pub fn deci_kelvin(v: u32) -> Option<f32> {
    let c = (v as f32 - 2732.0) / 10.0;
    (c > 0.0 && c <= 150.0).then_some(c)
}

/// The folder of a service from its `ImagePath` ("\"C:\…\ipf_uf.exe\"", `\SystemRoot\…`,
/// `%SystemRoot%\…` or `System32\…`), with `windir` for the relative forms.
pub fn service_dir(image_path: &str, windir: &str) -> Option<String> {
    let s = image_path.trim().trim_start_matches('"');
    let end = s.to_ascii_lowercase().find(".exe")? + 4;
    let exe = &s[..end];
    let lower = exe.to_ascii_lowercase();
    let root = windir.trim_end_matches('\\');
    let exe = if let Some(n) = [r"\systemroot\", r"%systemroot%\"].iter().find(|p| lower.starts_with(*p)).map(|p| p.len()) {
        format!("{root}\\{}", &exe[n..])
    } else if lower.starts_with(r"system32\") {
        format!("{root}\\{exe}")
    } else if let Some(rest) = exe.strip_prefix(r"\??\") {
        rest.to_string()
    } else {
        exe.to_string()
    };
    let dir = &exe[..exe.rfind('\\')?];
    let absolute = dir.as_bytes().get(1..3) == Some(b":\\".as_slice()) || dir.starts_with(r"\\");
    absolute.then(|| dir.to_string())
}

/// A participant the framework announced, with its domains.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Participant {
    pub handle: u64,
    pub name: String,
    pub desc: String,
    /// ESIF's bus enumerator: 1 is PCI.
    pub bus: i32,
    pub pci_vendor: u16,
    pub domains: Vec<Domain>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Domain {
    pub handle: u64,
    pub name: String,
    pub ty: i32,
}

/// The processor's participant ("TCPU", else Intel's PCI device) as (participant, package domain,
/// graphics domain).
pub fn cpu_domains(parts: &[Participant]) -> Option<(u64, u64, Option<u64>)> {
    let p = parts
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case("TCPU"))
        .or_else(|| parts.iter().find(|p| p.bus == 1 && p.pci_vendor == 0x8086 && !p.domains.is_empty()))?;
    let named = |n: &str| p.domains.iter().find(|d| d.name.eq_ignore_ascii_case(n)).map(|d| d.handle);
    let package = named("PKG").or_else(|| p.domains.first().map(|d| d.handle))?;
    Some((p.handle, package, named("GFX")))
}

#[cfg(windows)]
pub use sys::Dtt;

#[cfg(windows)]
mod sys {
    use super::*;
    use std::ffi::c_void;
    use std::ptr::{addr_of, null_mut, read_unaligned};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    const ESIF_INVALID_HANDLE: u64 = u64::MAX;
    const IFACE_TYPE_APPLICATION: i32 = 0;
    const IFACE_TYPE_IPF_CLIENT: i32 = 7;
    const IPF_INTERFACE_VERSION: u16 = 1;
    const APP_INTERFACE_VERSION: u16 = 4;
    /// The client SDK version TMOP is written to; the framework accepts a client of its own
    /// major.minor and refuses others.
    const CLIENT_SDK_VERSION: &[u8] = b"1.0.11200";
    const ESIF_DATA_TEMPERATURE: i32 = 6;
    const ESIF_DATA_VOID: i32 = 24;
    const GET_TEMPERATURE: i32 = 14;
    const INSTANCE_INVALID: u8 = 255;
    const E_SESSION_DISCONNECTED: i32 = 3700;

    const READ_EVERY: Duration = Duration::from_secs(2);
    /// After a failed connection.
    const RETRY: Duration = Duration::from_secs(30);
    /// A reading older than this is none.
    const STALE: Duration = Duration::from_secs(10);
    /// The worker stops reading (and stays connected) when no collector asked for this long.
    const IDLE: Duration = Duration::from_secs(10);
    /// How long the participants may take to arrive after connecting.
    const ANNOUNCE_WAIT: Duration = Duration::from_secs(5);

    /// `EsifData` (packed, 20 bytes).
    #[repr(C, packed)]
    #[derive(Clone, Copy)]
    struct EsifData {
        ty: i32,
        buf: *mut c_void,
        buf_len: u32,
        data_len: u32,
    }

    /// `EsifIfaceHdr` (8 bytes).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct IfaceHdr {
        ty: i32,
        version: u16,
        size: u16,
    }

    /// `IpfIface` (packed, 156 bytes): what `GetIpfInterface` fills.
    #[repr(C, packed)]
    struct IpfIface {
        hdr: IfaceHdr,
        core_version: [u8; 20],
        core_sdk_version: [u8; 20],
        client_sdk_version: [u8; 20],
        init: Option<unsafe extern "C" fn() -> i32>,
        exit: Option<unsafe extern "C" fn()>,
        set_app_iface: Option<unsafe extern "C" fn(*const AppInterfaceSet) -> i32>,
        session_create: Option<unsafe extern "C" fn(*mut SessionInfo) -> u64>,
        session_destroy: Option<unsafe extern "C" fn(u64)>,
        session_connect: Option<unsafe extern "C" fn(u64) -> i32>,
        session_disconnect: Option<unsafe extern "C" fn(u64)>,
        /// Wait for stop, execute, register and unregister event: not used.
        unused: [*mut c_void; 4],
    }

    /// `IpfSessionInfo` revision 1 (packed, 1456 bytes).
    #[repr(C, packed)]
    struct SessionInfo {
        revision: u32,
        app_name: [u8; 64],
        app_version: [u8; 20],
        app_description: [u8; 64],
        app_intro: [u8; 1024],
        server_addr: [u8; 260],
        sdk_version: [u8; 20],
    }

    type PrimitiveFn = unsafe extern "C" fn(u64, u64, u64, *mut EsifData, *mut EsifData, i32, u8) -> i32;

    /// `EsifInterface` (packed, 8 pointers): what the framework hands the app in AppCreate.
    #[repr(C, packed)]
    struct EsifInterface {
        get_config: *mut c_void,
        set_config: *mut c_void,
        primitive: Option<PrimitiveFn>,
        unused: [*mut c_void; 5],
    }

    /// `AppInterface` version 4 (packed, 15 pointers): the callbacks TMOP gives the framework.
    #[repr(C, packed)]
    struct AppInterface {
        create: Option<unsafe extern "C" fn(*mut AppInterfaceSet, u64, *mut u64, *mut c_void, i32) -> i32>,
        destroy: Option<unsafe extern "C" fn(u64) -> i32>,
        /// Suspend, resume, get version, command, get intro, get description: optional.
        optional: [*mut c_void; 6],
        get_name: Option<unsafe extern "C" fn(*mut EsifData) -> i32>,
        get_status: *mut c_void,
        participant_create: Option<unsafe extern "C" fn(u64, u64, *const u8, i32) -> i32>,
        participant_destroy: Option<unsafe extern "C" fn(u64, u64) -> i32>,
        domain_create: Option<unsafe extern "C" fn(u64, u64, u64, *const u8, i32) -> i32>,
        domain_destroy: Option<unsafe extern "C" fn(u64, u64, u64) -> i32>,
        event: *mut c_void,
    }

    /// `AppInterfaceSet` (packed, 192 bytes).
    #[repr(C, packed)]
    struct AppInterfaceSet {
        hdr: IfaceHdr,
        app: AppInterface,
        esif: EsifInterface,
    }

    /// What the callbacks learn: they run on the framework's thread. One session per process.
    struct Session {
        primitive: Option<PrimitiveFn>,
        esif: u64,
        participants: Vec<Participant>,
        /// The framework ended the session (disconnected, service stopped).
        destroyed: bool,
    }

    static SESSION: Mutex<Session> = Mutex::new(Session { primitive: None, esif: ESIF_INVALID_HANDLE, participants: Vec::new(), destroyed: false });

    fn session() -> MutexGuard<'static, Session> {
        SESSION.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The NUL-terminated text of the `EsifData` at `at`.
    ///
    /// # Safety
    /// `at` points at an `EsifData` whose buffer, if any, holds `buf_len` bytes.
    unsafe fn esif_string(at: *const u8) -> String {
        let d: EsifData = read_unaligned(at.cast());
        let (buf, len) = (d.buf, d.buf_len);
        if buf.is_null() || len == 0 {
            return String::new();
        }
        let bytes = std::slice::from_raw_parts(buf.cast::<u8>(), (len as usize).min(256));
        let end = bytes.iter().position(|c| *c == 0).unwrap_or(bytes.len());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    }

    unsafe extern "C" fn on_create(set: *mut AppInterfaceSet, esif: u64, _app: *mut u64, _data: *mut c_void, _state: i32) -> i32 {
        if !set.is_null() {
            // The packed field is copied, never referenced.
            let primitive = read_unaligned(addr_of!((*set).esif.primitive));
            let mut s = session();
            s.primitive = primitive;
            s.esif = esif;
            s.destroyed = false;
        }
        0
    }

    unsafe extern "C" fn on_destroy(_app: u64) -> i32 {
        let mut s = session();
        s.destroyed = true;
        s.primitive = None;
        0
    }

    /// Not called while the session names itself (it does); the framework's name stands.
    unsafe extern "C" fn on_get_name(_name: *mut EsifData) -> i32 {
        0
    }

    /// `AppParticipantData` (packed, 228 bytes): name at 44, description at 64, bus enumerator at
    /// 148, PCI vendor at 216.
    unsafe extern "C" fn on_participant_create(_app: u64, handle: u64, data: *const u8, _state: i32) -> i32 {
        if !data.is_null() {
            let p = Participant {
                handle,
                name: esif_string(data.add(44)),
                desc: esif_string(data.add(64)),
                bus: read_unaligned(data.add(148).cast::<i32>()),
                pci_vendor: read_unaligned(data.add(216).cast::<u16>()),
                domains: Vec::new(),
            };
            let mut s = session();
            s.participants.retain(|x| x.handle != handle);
            s.participants.push(p);
        }
        0
    }

    unsafe extern "C" fn on_participant_destroy(_app: u64, handle: u64) -> i32 {
        session().participants.retain(|p| p.handle != handle);
        0
    }

    /// `AppDomainData` (packed, 104 bytes): name at 4, type at 64.
    unsafe extern "C" fn on_domain_create(_app: u64, participant: u64, handle: u64, data: *const u8, _state: i32) -> i32 {
        if !data.is_null() {
            let d = Domain { handle, name: esif_string(data.add(4)), ty: read_unaligned(data.add(64).cast::<i32>()) };
            let mut s = session();
            if let Some(p) = s.participants.iter_mut().find(|p| p.handle == participant) {
                p.domains.retain(|x| x.handle != handle);
                p.domains.push(d);
            }
        }
        0
    }

    unsafe extern "C" fn on_domain_destroy(_app: u64, participant: u64, handle: u64) -> i32 {
        if let Some(p) = session().participants.iter_mut().find(|p| p.handle == participant) {
            p.domains.retain(|d| d.handle != handle);
        }
        0
    }

    /// The latest readings, written by the worker.
    struct Latest {
        cpu: Option<(f32, Instant)>,
        gfx: Option<(f32, Instant)>,
        status: String,
        /// When a collector last asked: the worker reads only while one does.
        asked: Option<Instant>,
    }

    /// The process's one worker and what it read. The framework is set up once per process and
    /// ends a second session of the same name, so every [`Dtt`] shares this.
    static LATEST: Mutex<Latest> = Mutex::new(Latest { cpu: None, gfx: None, status: String::new(), asked: None });
    static STARTED: AtomicBool = AtomicBool::new(false);

    fn latest() -> MutexGuard<'static, Latest> {
        LATEST.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The collector's side: starts the process's worker on first use and reads what it last
    /// read. The worker stays connected for the life of the process and reads only while asked.
    #[derive(Default)]
    pub struct Dtt {
        /// `Some(true)`: not an Intel processor, switched off, or no thread.
        off: Option<bool>,
    }

    impl Dtt {
        /// The CPU package's and the integrated graphics' temperatures as last read, and the
        /// status for the sources line (`None` where Dynamic Tuning does not apply).
        pub fn sample(&mut self) -> (Option<f32>, Option<f32>, Option<String>) {
            let off = *self.off.get_or_insert_with(|| {
                let intel = super::super::common::cpu_brand().to_ascii_lowercase().contains("intel");
                if !intel || std::env::var_os("TMOP_DISABLE_INTEL_DTT").is_some_and(|v| v == "1") {
                    return true;
                }
                if STARTED.swap(true, Ordering::SeqCst) {
                    return false;
                }
                latest().status = "connecting".into();
                let spawned = std::thread::Builder::new().name("tmop-dtt".into()).spawn(worker);
                if spawned.is_err() {
                    STARTED.store(false, Ordering::SeqCst);
                }
                spawned.is_err()
            });
            if off {
                return (None, None, None);
            }
            let mut l = latest();
            l.asked = Some(Instant::now());
            let fresh = |r: Option<(f32, Instant)>| r.filter(|r| r.1.elapsed() <= STALE).map(|r| r.0);
            (fresh(l.cpu), fresh(l.gfx), Some(l.status.clone()))
        }
    }

    /// The folder of the `ipfsvc` service, where its `ipfcore.dll` is.
    fn ipf_dir() -> Option<String> {
        use crate::pro::winutil::{Key, View};
        use windows::Win32::System::Registry::HKEY_LOCAL_MACHINE;
        let image = Key::open(HKEY_LOCAL_MACHINE, r"SYSTEM\CurrentControlSet\Services\ipfsvc", View::Default)?.string("ImagePath")?;
        let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        service_dir(&image, &windir)
    }

    /// Loads `ipfcore.dll` from the service's folder (its own dependencies from there and System32
    /// only) and asks for the client interface.
    fn open_interface() -> Result<IpfIface, &'static str> {
        use windows::core::{s, PCWSTR};
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_FLAGS, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32};
        let dir = ipf_dir().ok_or("not installed")?;
        let path: Vec<u16> = format!("{dir}\\ipfcore.dll").encode_utf16().chain(Some(0)).collect();
        let flags = LOAD_LIBRARY_FLAGS(LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR.0 | LOAD_LIBRARY_SEARCH_SYSTEM32.0);
        // SAFETY: a valid wide path; the export has the signature of `GetIpfInterface`
        // (ipf_core_iface.h) and fills the zeroed interface whose header says its type and size.
        unsafe {
            let lib = LoadLibraryExW(PCWSTR(path.as_ptr()), None, flags).map_err(|_| "ipfcore.dll did not load")?;
            let f = GetProcAddress(lib, s!("GetIpfInterface")).ok_or("ipfcore.dll has no GetIpfInterface")?;
            let get: unsafe extern "C" fn(*mut IpfIface) -> i32 = std::mem::transmute(f);
            let mut iface: IpfIface = std::mem::zeroed();
            iface.hdr = IfaceHdr { ty: IFACE_TYPE_IPF_CLIENT, version: IPF_INTERFACE_VERSION, size: std::mem::size_of::<IpfIface>() as u16 };
            let mut v = [0u8; 20];
            v[..CLIENT_SDK_VERSION.len()].copy_from_slice(CLIENT_SDK_VERSION);
            iface.client_sdk_version = v;
            if get(&mut iface) != 0 {
                return Err("this version is not supported");
            }
            Ok(iface)
        }
    }

    fn set_status(status: &str) {
        let mut l = latest();
        if l.status != status {
            l.status = status.to_string();
        }
    }

    /// No collector asked for a while (the app closed its sampler, or a test ended).
    fn unasked() -> bool {
        latest().asked.is_none_or(|t| t.elapsed() > IDLE)
    }

    /// One temperature: `Err` with ESIF's code when the call fails.
    fn temperature(primitive: PrimitiveFn, esif: u64, participant: u64, domain: u64) -> Result<Option<f32>, i32> {
        let mut v = 0u32;
        let mut req = EsifData { ty: ESIF_DATA_VOID, buf: null_mut(), buf_len: 0, data_len: 0 };
        let mut rsp = EsifData { ty: ESIF_DATA_TEMPERATURE, buf: (&mut v as *mut u32).cast(), buf_len: 4, data_len: 0 };
        // SAFETY: the framework's primitive function with valid request and response buffers.
        let rc = unsafe { primitive(esif, participant, domain, &mut req, &mut rsp, GET_TEMPERATURE, INSTANCE_INVALID) };
        if rc == 0 {
            Ok(deci_kelvin(v))
        } else {
            Err(rc)
        }
    }

    /// The process's one worker: sets the framework up once, connects, reads every
    /// [`READ_EVERY`] while asked and reconnects when the framework ends the session.
    fn worker() {
        let iface = match open_interface() {
            Ok(i) => i,
            Err(e) => return set_status(e),
        };
        // Copied out of the packed interface.
        let (init, set_app, create, destroy, connect, disconnect) = (iface.init, iface.set_app_iface, iface.session_create, iface.session_destroy, iface.session_connect, iface.session_disconnect);
        let (Some(init), Some(set_app), Some(create), Some(destroy), Some(connect), Some(disconnect)) = (init, set_app, create, destroy, connect, disconnect) else {
            return set_status("incomplete interface");
        };
        // SAFETY: the framework's own functions, called in the order its header asks for; the
        // interface set is copied by the call, the session info is a zeroed local.
        unsafe {
            if init() != 0 {
                return set_status("did not start");
            }
            let set = AppInterfaceSet {
                hdr: IfaceHdr { ty: IFACE_TYPE_APPLICATION, version: APP_INTERFACE_VERSION, size: std::mem::size_of::<AppInterfaceSet>() as u16 },
                app: AppInterface {
                    create: Some(on_create),
                    destroy: Some(on_destroy),
                    optional: [null_mut(); 6],
                    get_name: Some(on_get_name),
                    get_status: null_mut(),
                    participant_create: Some(on_participant_create),
                    participant_destroy: Some(on_participant_destroy),
                    domain_create: Some(on_domain_create),
                    domain_destroy: Some(on_domain_destroy),
                    event: null_mut(),
                },
                esif: std::mem::zeroed(),
            };
            if set_app(&set) != 0 {
                return set_status("refused TMOP's callbacks");
            }
            loop {
                let mut info: SessionInfo = std::mem::zeroed();
                info.revision = 1;
                // A name of its own: the service ends a second session of the same name.
                let name = format!("tmop-{}", std::process::id());
                let mut n = [0u8; 64];
                n[..name.len().min(63)].copy_from_slice(&name.as_bytes()[..name.len().min(63)]);
                info.app_name = n;
                let handle = create(&mut info);
                if handle == ESIF_INVALID_HANDLE {
                    set_status("no session");
                    std::thread::sleep(RETRY);
                    continue;
                }
                {
                    let mut s = session();
                    s.participants.clear();
                    s.destroyed = false;
                }
                if connect(handle) != 0 {
                    set_status("service not answering");
                    destroy(handle);
                    std::thread::sleep(RETRY);
                    continue;
                }
                read_loop();
                disconnect(handle);
                destroy(handle);
                std::thread::sleep(Duration::from_secs(5));
            }
        }
    }

    /// Reads until the session ends; pauses while no collector asks.
    fn read_loop() {
        let connected = Instant::now();
        loop {
            if unasked() {
                std::thread::sleep(READ_EVERY);
                continue;
            }
            // Copied out, so no call into the framework holds the lock its callbacks take.
            let (primitive, esif, cpu, destroyed) = {
                let s = session();
                (s.primitive, s.esif, cpu_domains(&s.participants), s.destroyed)
            };
            if destroyed {
                set_status("session ended, reconnecting");
                return;
            }
            match (primitive, cpu) {
                (Some(primitive), Some((part, package, gfx))) => {
                    let now = Instant::now();
                    match temperature(primitive, esif, part, package) {
                        Ok(c) => {
                            let gfx = gfx.and_then(|d| temperature(primitive, esif, part, d).ok().flatten());
                            let mut l = latest();
                            l.cpu = c.map(|c| (c, now));
                            l.gfx = gfx.map(|c| (c, now));
                            l.status = if c.is_some() { "CPU Package".into() } else { "no package reading".into() };
                        }
                        Err(E_SESSION_DISCONNECTED) => {
                            set_status("session ended, reconnecting");
                            return;
                        }
                        Err(rc) => set_status(&format!("temperature refused (error {rc})")),
                    }
                }
                _ if connected.elapsed() < ANNOUNCE_WAIT => {}
                _ => set_status("reports no processor temperature here"),
            }
            std::thread::sleep(if cpu.is_some() { READ_EVERY } else { Duration::from_millis(250) });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The layouts the framework checks (its header sizes).
        #[test]
        fn layouts_match_the_headers() {
            assert_eq!(std::mem::size_of::<EsifData>(), 20);
            assert_eq!(std::mem::size_of::<IfaceHdr>(), 8);
            assert_eq!(std::mem::size_of::<IpfIface>(), 156);
            assert_eq!(std::mem::size_of::<SessionInfo>(), 1456);
            assert_eq!(std::mem::size_of::<AppInterface>(), 120);
            assert_eq!(std::mem::size_of::<EsifInterface>(), 64);
            assert_eq!(std::mem::size_of::<AppInterfaceSet>(), 192);
        }

        /// Where Dynamic Tuning runs, the CPU package reads within a few seconds; elsewhere the
        /// status says why not. Prints what it found.
        #[test]
        fn reads_the_package_where_installed() {
            let mut d = Dtt::default();
            let mut got = d.sample();
            let start = Instant::now();
            while got.0.is_none() && got.2.as_deref().is_some_and(|s| s == "connecting" || s.contains("reconnecting")) && start.elapsed() < Duration::from_secs(20) {
                std::thread::sleep(Duration::from_millis(200));
                got = d.sample();
            }
            // Past "connecting", a reading or a reason.
            let deadline = Instant::now() + Duration::from_secs(4);
            while got.0.is_none() && Instant::now() < deadline && ipf_dir().is_some() {
                std::thread::sleep(Duration::from_millis(200));
                got = d.sample();
            }
            println!("Intel DTT: cpu {:?} gfx {:?} status {:?} (ipfsvc folder {:?})", got.0, got.1, got.2, ipf_dir());
            if let Some(c) = got.0 {
                assert!(c > 0.0 && c <= 150.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deci_kelvin_to_celsius() {
        assert_eq!(deci_kelvin(3622), Some(89.0));
        assert_eq!(deci_kelvin(3332), Some(60.0));
        assert_eq!(deci_kelvin(2732), None, "an unpopulated thermistor reads 0 °C");
        assert_eq!(deci_kelvin(0), None);
        assert_eq!(deci_kelvin(6000), None);
    }

    #[test]
    fn service_folder_from_image_path() {
        let w = r"C:\WINDOWS";
        assert_eq!(
            service_dir(r#""C:\WINDOWS\System32\DriverStore\FileRepository\ipf_cpu.inf_amd64_7218f3b363a821fe\ipf_uf.exe""#, w).as_deref(),
            Some(r"C:\WINDOWS\System32\DriverStore\FileRepository\ipf_cpu.inf_amd64_7218f3b363a821fe")
        );
        assert_eq!(service_dir(r"\SystemRoot\System32\DriverStore\x\ipf_uf.exe -service", w).as_deref(), Some(r"C:\WINDOWS\System32\DriverStore\x"));
        assert_eq!(service_dir(r"%SystemRoot%\System32\x\ipf_uf.exe", w).as_deref(), Some(r"C:\WINDOWS\System32\x"));
        assert_eq!(service_dir(r"System32\x\ipf_uf.exe", w).as_deref(), Some(r"C:\WINDOWS\System32\x"));
        assert_eq!(service_dir(r"C:\Program Files\Intel\ipf_uf.EXE /run", w).as_deref(), Some(r"C:\Program Files\Intel"));
        assert_eq!(service_dir("ipf_uf.exe", w), None, "a bare name says no folder");
        assert_eq!(service_dir("", w), None);
    }

    #[test]
    fn the_processor_participant_and_its_domains() {
        let d = |handle, name: &str, ty| Domain { handle, name: name.into(), ty };
        let sensor = Participant { handle: 3, name: "SEN1".into(), desc: "CPU Sensor".into(), domains: vec![d(30, "D0", 0)], ..Default::default() };
        let tcpu = Participant { handle: 8, name: "TCPU".into(), bus: 1, pci_vendor: 0x8086, domains: vec![d(80, "CPU", 0), d(81, "PKG", 9), d(82, "GFX", 1)], ..Default::default() };
        assert_eq!(cpu_domains(&[sensor.clone(), tcpu.clone()]), Some((8, 81, Some(82))));
        // Renamed, it is still Intel's PCI device; without a package domain, its first.
        let other = Participant { name: "B0D4".into(), domains: vec![d(90, "CPU", 0)], ..tcpu };
        assert_eq!(cpu_domains(&[other]), Some((8, 90, None)));
        assert_eq!(cpu_domains(&[sensor]), None, "a board thermistor is not the processor");
        assert_eq!(cpu_domains(&[]), None);
    }
}
