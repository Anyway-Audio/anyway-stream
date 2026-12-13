//! Calls the plug-in the way Core Audio does, in this process.
use paradiso_card_plugin::abi::*;
use paradiso_card_plugin::{reset_for_tests, ParadisoCard_Create};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Mutex, MutexGuard};

/// The plug-in has one global state: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// A stand-in for Core Audio's side of the plug-in: storage in a map, and a
/// record of every configuration change the plug-in asks for.
#[repr(C)]
struct FakeHost {
    iface: HostInterface,
    storage: Mutex<HashMap<String, String>>,
    requests: Mutex<Vec<(u32, u64)>>,
}

impl FakeHost {
    fn new() -> Box<FakeHost> {
        Box::new(FakeHost {
            iface: HostInterface {
                properties_changed: fake_properties_changed,
                copy_from_storage: fake_copy_from_storage,
                write_to_storage: fake_write_to_storage,
                delete_from_storage: fake_delete_from_storage,
                request_device_configuration_change: fake_request_change,
            },
            storage: Mutex::new(HashMap::new()),
            requests: Mutex::new(Vec::new()),
        })
    }
    fn as_host(&self) -> Host {
        &self.iface
    }
    #[allow(dead_code)]
    fn requests(&self) -> Vec<(u32, u64)> {
        self.requests.lock().unwrap().clone()
    }
    #[allow(dead_code)]
    fn stored(&self, key: &str) -> Option<String> {
        self.storage.lock().unwrap().get(key).cloned()
    }
}

unsafe fn fake(host: Host) -> &'static FakeHost {
    &*(host as *const FakeHost)
}
unsafe extern "C" fn fake_properties_changed(_h: Host, _obj: u32, _n: u32, _a: *const Addr) -> OSStatus {
    0
}
unsafe extern "C" fn fake_copy_from_storage(h: Host, key: *const c_void, out: *mut *const c_void) -> OSStatus {
    let key = from_cfstr(key);
    *out = match fake(h).storage.lock().unwrap().get(&key) {
        Some(v) => cfstr(v),
        None => std::ptr::null(),
    };
    0
}
unsafe extern "C" fn fake_write_to_storage(h: Host, key: *const c_void, data: *const c_void) -> OSStatus {
    fake(h).storage.lock().unwrap().insert(from_cfstr(key), from_cfstr(data));
    0
}
unsafe extern "C" fn fake_delete_from_storage(h: Host, key: *const c_void) -> OSStatus {
    fake(h).storage.lock().unwrap().remove(&from_cfstr(key));
    0
}
unsafe extern "C" fn fake_request_change(h: Host, dev: u32, action: u64, _info: *mut c_void) -> OSStatus {
    fake(h).requests.lock().unwrap().push((dev, action));
    0
}

/// The plug-in as Core Audio holds it.
struct Card {
    drv: Drv,
    host: Box<FakeHost>,
}

impl Card {
    /// A freshly initialised card with an empty fake host.
    fn start() -> Card {
        reset_for_tests();
        let host = FakeHost::new();
        let drv = unsafe {
            let uuid = CFUUIDCreateFromUUIDBytes(std::ptr::null(), TYPE_UUID);
            let drv = ParadisoCard_Create(std::ptr::null(), uuid);
            CFRelease(uuid);
            drv
        };
        assert!(!drv.is_null(), "factory returned nothing");
        let card = Card { drv, host };
        assert_eq!(unsafe { (card.iface().initialize)(drv, card.host.as_host()) }, 0);
        card
    }
    fn iface(&self) -> &Interface {
        unsafe { &**(self.drv as *const *const Interface) }
    }
    fn has(&self, obj: u32, a: &Addr) -> bool {
        unsafe { (self.iface().has_property)(self.drv, obj, 0, a) != 0 }
    }
    /// The raw bytes of a property, after checking size and data agree.
    fn get(&self, obj: u32, a: &Addr) -> Result<Vec<u8>, OSStatus> {
        unsafe {
            let mut size = 0u32;
            let st = (self.iface().get_size)(self.drv, obj, 0, a, 0, std::ptr::null(), &mut size);
            if st != 0 {
                return Err(st);
            }
            let mut data = vec![0u8; size as usize];
            let mut got = 0u32;
            let st = (self.iface().get_data)(
                self.drv,
                obj,
                0,
                a,
                0,
                std::ptr::null(),
                size,
                &mut got,
                data.as_mut_ptr() as _,
            );
            if st != 0 {
                return Err(st);
            }
            assert_eq!(got, size, "data and size disagree for {}", four(a.sel));
            Ok(data)
        }
    }
    fn get_text(&self, obj: u32, a: &Addr) -> String {
        let b = self.get(obj, a).expect("text property");
        assert_eq!(b.len(), 8);
        unsafe {
            let p = usize::from_ne_bytes(b.try_into().unwrap()) as *const c_void;
            assert!(!p.is_null());
            let s = from_cfstr(p);
            CFRelease(p);
            s
        }
    }
    fn get_u32s(&self, obj: u32, a: &Addr) -> Vec<u32> {
        self.get(obj, a)
            .expect("number property")
            .chunks(4)
            .map(|c| u32::from_ne_bytes(c.try_into().unwrap()))
            .collect()
    }
}

fn four(v: u32) -> String {
    String::from_utf8_lossy(&v.to_be_bytes()).into_owned()
}
fn addr(sel: &str, scope: &str, elem: u32) -> Addr {
    Addr {
        sel: fcc(sel.as_bytes().try_into().unwrap()),
        scope: fcc(scope.as_bytes().try_into().unwrap()),
        elem,
    }
}

const BAD_OBJECT: OSStatus = fcc(b"!obj") as i32;
const TEXT: [&str; 8] = ["lnam", "lmak", "rsrc", "uid ", "muid", "lchn", "pdCh", "pdSt"];

#[test]
fn every_property_answers() {
    let _turn = serial();
    unsafe {
        let wrong = CFUUIDCreateFromUUIDBytes(std::ptr::null(), DRIVER_IID);
        assert!(ParadisoCard_Create(std::ptr::null(), wrong).is_null(), "factory accepted the wrong type");
        CFRelease(wrong);
    }
    let card = Card::start();
    let mut out = std::ptr::null_mut();
    assert_eq!(unsafe { (card.iface().query)(card.drv, DRIVER_IID, &mut out) }, 0);
    assert_eq!(out, card.drv);

    let sels = [
        "bcls", "clas", "stdv", "lnam", "lmak", "ownd", "dev#", "box#", "clk#", "rsrc", "uid ", "muid", "tran",
        "akin", "clkd", "livn", "goin", "dflt", "sflt", "ltnc", "saft", "stm#", "ctrl", "nsrt", "nsr#", "hidn",
        "dch2", "srnd", "ring", "cust", "cstb", "sact", "sdir", "term", "schn", "sfmt", "pft ", "sfma", "pfta",
        "uidd", "lchn", "pdCh", "pdSt", "zzzz",
    ];
    let mut answered = 0;
    for obj in 1..=4u32 {
        for sel in sels {
            for scope in ["glob", "inpt", "outp"] {
                for elem in [0, 1] {
                    let a = addr(sel, scope, elem);
                    if !card.has(obj, &a) {
                        continue;
                    }
                    if TEXT.contains(&sel) {
                        card.get_text(obj, &a);
                    } else {
                        card.get(obj, &a).unwrap_or_else(|st| panic!("object {obj} {sel} {scope}: {st}"));
                    }
                    answered += 1;
                }
            }
        }
        assert!(!card.has(obj, &addr("zzzz", "glob", 0)), "object {obj} claims zzzz");
    }
    assert!(answered > 100, "only {answered} answers");

    assert_eq!(card.get_text(2, &addr("lnam", "glob", 0)), "Paradiso");
    assert_eq!(card.get_text(2, &addr("lmak", "glob", 0)), "Paradiso");
    assert_eq!(card.get_text(2, &addr("uid ", "glob", 0)), "ParadisoCard_UID");
    assert_eq!(card.get_text(2, &addr("lchn", "inpt", 1)), "Paradiso 1");
    assert_eq!(card.get_u32s(2, &addr("stm#", "glob", 0)), [3, 4]);
    assert_eq!(card.get_u32s(2, &addr("stm#", "inpt", 0)), [3]);
    assert_eq!(card.get_u32s(2, &addr("stm#", "outp", 0)), [4]);
    assert_eq!(card.get_u32s(2, &addr("dflt", "glob", 0)), [1]);
    assert_eq!(card.get_u32s(2, &addr("sflt", "glob", 0)), [0]);
    assert_eq!(card.get_u32s(2, &addr("dch2", "outp", 0)), [1, 2]);

    let f = card.get(3, &addr("sfmt", "glob", 0)).unwrap();
    assert_eq!(f64::from_ne_bytes(f[0..8].try_into().unwrap()), 48_000.0);
    let w = |at: usize| u32::from_ne_bytes(f[at..at + 4].try_into().unwrap());
    assert_eq!(w(8), fcc(b"lpcm"));
    assert_eq!(w(24), 8, "bytes per frame");
    assert_eq!(w(28), 2, "channels");

    assert_eq!(card.get_text(2, &addr("pdCh", "glob", 0)), "2,2");
    card.get_text(2, &addr("pdSt", "glob", 0));
    let settable = |sel| {
        let mut out = 9u8;
        assert_eq!(unsafe { (card.iface().is_settable)(card.drv, 2, 0, &addr(sel, "glob", 0), &mut out) }, 0);
        out != 0
    };
    assert!(settable("pdCh"));
    assert!(!settable("pdSt"));
    assert!(!settable("lnam"));

    // The device is found by its UID.
    unsafe {
        let uid = cfstr("ParadisoCard_UID");
        let a = addr("uidd", "glob", 0);
        let mut id = 0u32;
        let mut got = 0u32;
        let st = (card.iface().get_data)(card.drv, 1, 0, &a, 8, &uid as *const _ as _, 4, &mut got, &mut id as *mut _ as _);
        CFRelease(uid);
        assert_eq!((st, got, id), (0, 4, 2));
    }

    assert!(!card.has(9, &addr("lnam", "glob", 0)));
    assert_eq!(card.get(9, &addr("lnam", "glob", 0)), Err(BAD_OBJECT));
    let mut out = 0u8;
    assert_eq!(unsafe { (card.iface().is_settable)(card.drv, 9, 0, &addr("lnam", "glob", 0), &mut out) }, BAD_OBJECT);
}

const BAD_SIZE: OSStatus = fcc(b"!siz") as i32;

/// get_data with a caller-chosen buffer: (status, bytes written).
unsafe fn get_raw(card: &Card, obj: u32, a: &Addr, size: u32, out: *mut c_void) -> (OSStatus, u32) {
    let mut got = 0u32;
    let st = (card.iface().get_data)(card.drv, obj, 0, a, 0, std::ptr::null(), size, &mut got, out);
    (st, got)
}

#[test]
fn empty_property_needs_no_buffer() {
    let _turn = serial();
    let card = Card::start();
    for (obj, sel) in [(1, "box#"), (1, "clk#"), (2, "ctrl")] {
        let r = unsafe { get_raw(&card, obj, &addr(sel, "glob", 0), 0, std::ptr::null_mut()) };
        assert_eq!(r, (0, 0), "{sel}");
    }
    // A property with bytes to write still needs somewhere to put them.
    let r = unsafe { get_raw(&card, 2, &addr("livn", "glob", 0), 4, std::ptr::null_mut()) };
    assert_ne!(r.0, 0);
}

#[test]
fn short_buffer_is_bad_size_for_a_scalar_not_a_list() {
    let _turn = serial();
    let card = Card::start();
    let mut buf = [0u8; 8];
    for (obj, sel) in [(2, "livn"), (2, "nsrt"), (3, "sfmt")] {
        let r = unsafe { get_raw(&card, obj, &addr(sel, "glob", 0), 2, buf.as_mut_ptr() as _) };
        assert_eq!(r.0, BAD_SIZE, "{sel}");
    }
    // A list gives the part that fits.
    let r = unsafe { get_raw(&card, 2, &addr("stm#", "glob", 0), 4, buf.as_mut_ptr() as _) };
    assert_eq!(r, (0, 4));
    assert_eq!(u32::from_ne_bytes(buf[..4].try_into().unwrap()), 3);
}
