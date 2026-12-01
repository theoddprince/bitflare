//! macOS backend: IOKit's SCSITaskDeviceInterface on authoring devices.
//!
//! Optical drives that can be driven with raw commands publish a nub whose
//! `SCSITaskDeviceCategory` property is `SCSITaskAuthoringDevice`. Commands need exclusive
//! access, which macOS refuses while the disc is mounted, so the disc is unmounted (with
//! `diskutil`) when the drive is opened and mounted again when it is closed.
//!
//! Interface IDs and vtable layouts are copied from Apple's `SCSITaskLib.h`
//! (apple-oss-distributions/IOSCSIArchitectureModelFamily, `UserClientLib/SCSITaskLib.h`).

#![allow(non_upper_case_globals, non_snake_case)]

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::{null, null_mut};
use std::time::Duration;

use crate::{CommandResult, DataDir, DevicePath, DriveTransport, Result, ScsiError, Sense};

type KernReturn = i32;
type IoReturn = i32;
type MachPort = u32;
type IoObject = MachPort;
type CfTypeRef = *const c_void;
type CfStringRef = *const c_void;
type CfDictionaryRef = *mut c_void;
type CfUuidRef = *const c_void;
type CfAllocatorRef = *const c_void;

const KERN_SUCCESS: KernReturn = 0;
/// `kIOReturnBusy`: exclusive access refused, typically because the disc is mounted.
const IO_RETURN_BUSY: IoReturn = 0xE00002D5_u32 as i32;
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const IO_REGISTRY_ITERATE_RECURSIVELY: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy)]
struct CfUuidBytes([u8; 16]);

#[repr(C)]
struct CfDictionaryCallBacks([u8; 0]);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFTypeDictionaryKeyCallBacks: CfDictionaryCallBacks;
    static kCFTypeDictionaryValueCallBacks: CfDictionaryCallBacks;
    fn CFDictionaryCreateMutable(alloc: CfAllocatorRef, capacity: isize, keys: *const CfDictionaryCallBacks, values: *const CfDictionaryCallBacks) -> CfDictionaryRef;
    fn CFDictionarySetValue(dict: CfDictionaryRef, key: *const c_void, value: *const c_void);
    fn CFStringCreateWithCString(alloc: CfAllocatorRef, s: *const c_char, encoding: u32) -> CfStringRef;
    fn CFStringGetCString(s: CfStringRef, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFGetTypeID(cf: CfTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFRelease(cf: CfTypeRef);
    fn CFUUIDGetConstantUUIDWithBytes(alloc: CfAllocatorRef, b0: u8, b1: u8, b2: u8, b3: u8, b4: u8, b5: u8, b6: u8, b7: u8, b8: u8, b9: u8, b10: u8, b11: u8, b12: u8, b13: u8, b14: u8, b15: u8) -> CfUuidRef;
    fn CFUUIDGetUUIDBytes(uuid: CfUuidRef) -> CfUuidBytes;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceGetMatchingServices(main_port: MachPort, matching: CfDictionaryRef, existing: *mut IoObject) -> KernReturn;
    fn IOIteratorNext(iterator: IoObject) -> IoObject;
    fn IOObjectRelease(object: IoObject) -> KernReturn;
    fn IORegistryEntryGetRegistryEntryID(entry: IoObject, id: *mut u64) -> KernReturn;
    fn IORegistryEntrySearchCFProperty(entry: IoObject, plane: *const c_char, key: CfStringRef, alloc: CfAllocatorRef, options: u32) -> CfTypeRef;
    fn IOCreatePlugInInterfaceForService(
        service: IoObject,
        plugin_type: CfUuidRef,
        interface_type: CfUuidRef,
        the_interface: *mut *mut *mut IoCfPlugInInterface,
        the_score: *mut i32,
    ) -> KernReturn;
    fn IODestroyPlugInInterface(interface: *mut *mut IoCfPlugInInterface) -> KernReturn;
}

/// IUNKNOWN_C_GUTS.
#[repr(C)]
struct IUnknown {
    _reserved: *mut c_void,
    query_interface: unsafe extern "C" fn(this: *mut c_void, iid: CfUuidBytes, out: *mut *mut c_void) -> i32,
    add_ref: unsafe extern "C" fn(this: *mut c_void) -> u32,
    release: unsafe extern "C" fn(this: *mut c_void) -> u32,
}

#[repr(C)]
struct IoCfPlugInInterface {
    base: IUnknown,
    version: u16,
    revision: u16,
    probe: *const c_void,
    start: *const c_void,
    stop: *const c_void,
}

#[repr(C)]
struct ScsiTaskDeviceInterface {
    base: IUnknown,
    version: u16,
    revision: u16,
    is_exclusive_access_available: unsafe extern "C" fn(this: *mut c_void) -> u8,
    add_callback_dispatcher_to_run_loop: *const c_void,
    remove_callback_dispatcher_from_run_loop: *const c_void,
    obtain_exclusive_access: unsafe extern "C" fn(this: *mut c_void) -> IoReturn,
    release_exclusive_access: unsafe extern "C" fn(this: *mut c_void) -> IoReturn,
    create_scsi_task: unsafe extern "C" fn(this: *mut c_void) -> *mut *mut ScsiTaskInterface,
}

#[repr(C)]
struct IoVirtualRange {
    address: u64,
    length: u64,
}

#[repr(C)]
struct ScsiTaskInterface {
    base: IUnknown,
    version: u16,
    revision: u16,
    is_task_active: *const c_void,
    set_task_attribute: *const c_void,
    get_task_attribute: *const c_void,
    set_command_descriptor_block: unsafe extern "C" fn(this: *mut c_void, cdb: *mut u8, size: u8) -> IoReturn,
    get_command_descriptor_block_size: *const c_void,
    get_command_descriptor_block: *const c_void,
    set_scatter_gather_entries: unsafe extern "C" fn(this: *mut c_void, list: *mut IoVirtualRange, entries: u8, count: u64, direction: u8) -> IoReturn,
    set_timeout_duration: unsafe extern "C" fn(this: *mut c_void, ms: u32) -> IoReturn,
    get_timeout_duration: *const c_void,
    set_task_completion_callback: *const c_void,
    execute_task_async: *const c_void,
    execute_task_sync: unsafe extern "C" fn(this: *mut c_void, sense: *mut [u8; 18], status: *mut u32, transferred: *mut u64) -> IoReturn,
}

// kSCSIDataTransfer_* (SCSITask.h).
const NO_DATA_TRANSFER: u8 = 0x00;
const FROM_INITIATOR_TO_TARGET: u8 = 0x01;
const FROM_TARGET_TO_INITIATOR: u8 = 0x02;

unsafe fn uuid(b: [u8; 16]) -> CfUuidRef {
    unsafe {
        CFUUIDGetConstantUUIDWithBytes(null(), b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15])
    }
}

/// kIOSCSITaskDeviceUserClientTypeID, 7D66678E-08A2-11D5-A1B8-0030657D052A.
const SCSI_TASK_DEVICE_USER_CLIENT_TYPE: [u8; 16] = [0x7D, 0x66, 0x67, 0x8E, 0x08, 0xA2, 0x11, 0xD5, 0xA1, 0xB8, 0x00, 0x30, 0x65, 0x7D, 0x05, 0x2A];
/// kIOSCSITaskDeviceInterfaceID, 1BBC4132-08A5-11D5-90ED-0030657D052A.
const SCSI_TASK_DEVICE_INTERFACE: [u8; 16] = [0x1B, 0xBC, 0x41, 0x32, 0x08, 0xA5, 0x11, 0xD5, 0x90, 0xED, 0x00, 0x30, 0x65, 0x7D, 0x05, 0x2A];
/// kIOCFPlugInInterfaceID (IOCFPlugIn.h), C244E858-109C-11D4-91D4-0050E4C6426F.
const CF_PLUGIN_INTERFACE: [u8; 16] = [0xC2, 0x44, 0xE8, 0x58, 0x10, 0x9C, 0x11, 0xD4, 0x91, 0xD4, 0x00, 0x50, 0xE4, 0xC6, 0x42, 0x6F];

fn cfstr(s: &str) -> CfStringRef {
    let c = CString::new(s).expect("no NUL in constant strings");
    unsafe { CFStringCreateWithCString(null(), c.as_ptr(), CF_STRING_ENCODING_UTF8) }
}

/// Reads a string property from the entry or any of its children.
fn search_string(entry: IoObject, key: &str) -> Option<String> {
    unsafe {
        let k = cfstr(key);
        let v = IORegistryEntrySearchCFProperty(entry, c"IOService".as_ptr(), k, null(), IO_REGISTRY_ITERATE_RECURSIVELY);
        CFRelease(k);
        if v.is_null() {
            return None;
        }
        let mut out = None;
        if CFGetTypeID(v) == CFStringGetTypeID() {
            let mut buf = [0 as c_char; 256];
            if CFStringGetCString(v, buf.as_mut_ptr(), buf.len() as isize, CF_STRING_ENCODING_UTF8) != 0 {
                out = Some(CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned());
            }
        }
        CFRelease(v);
        out
    }
}

/// Every authoring device, as (registry entry ID, service). The caller releases the services.
fn authoring_devices() -> Result<Vec<(u64, IoObject)>> {
    unsafe {
        let matching = CFDictionaryCreateMutable(null(), 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        let props = CFDictionaryCreateMutable(null(), 0, &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
        let (k, v, m) = (cfstr("SCSITaskDeviceCategory"), cfstr("SCSITaskAuthoringDevice"), cfstr("IOPropertyMatch"));
        CFDictionarySetValue(props, k, v);
        CFDictionarySetValue(matching, m, props);
        CFRelease(k);
        CFRelease(v);
        CFRelease(m);
        CFRelease(props);
        let mut iter: IoObject = 0;
        // The matching dictionary is consumed by this call.
        if IOServiceGetMatchingServices(0, matching, &mut iter) != KERN_SUCCESS {
            return Err(ScsiError::Unsupported("IOKit device matching failed"));
        }
        let mut out = Vec::new();
        loop {
            let s = IOIteratorNext(iter);
            if s == 0 {
                break;
            }
            let mut id = 0u64;
            IORegistryEntryGetRegistryEntryID(s, &mut id);
            out.push((id, s));
        }
        IOObjectRelease(iter);
        Ok(out)
    }
}

pub fn enumerate() -> Result<Vec<DevicePath>> {
    let mut list = Vec::new();
    for (n, (id, service)) in authoring_devices()?.into_iter().enumerate() {
        let label = search_string(service, "BSD Name").unwrap_or_else(|| format!("drive{}", n + 1));
        unsafe { IOObjectRelease(service) };
        list.push(DevicePath { path: format!("iokit:{id:x}"), label });
    }
    Ok(list)
}

/// Finds the service a path names: `iokit:<registry id>` as printed by [`enumerate`], a BSD
/// name such as `disk2`, or a 1-based drive number.
fn find(path: &str) -> Result<IoObject> {
    let want = path.trim().trim_start_matches("/dev/");
    let devices = authoring_devices()?;
    let mut found = None;
    for (n, (id, service)) in devices.iter().enumerate() {
        let hit = want.strip_prefix("iokit:").and_then(|h| u64::from_str_radix(h, 16).ok()) == Some(*id)
            || search_string(*service, "BSD Name").as_deref() == Some(want)
            || want.parse::<usize>().ok() == Some(n + 1);
        if hit && found.is_none() {
            found = Some(*service);
        } else {
            unsafe { IOObjectRelease(*service) };
        }
    }
    found.ok_or_else(|| ScsiError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, format!("no optical drive {path}"))))
}

fn diskutil(verb: &str, disk: &str) -> bool {
    std::process::Command::new("/usr/sbin/diskutil").args([verb, disk]).output().map(|o| o.status.success()).unwrap_or(false)
}

pub struct IoKitTransport {
    service: IoObject,
    plugin: *mut *mut IoCfPlugInInterface,
    device: *mut *mut ScsiTaskDeviceInterface,
    /// The disc was unmounted to get exclusive access and is mounted again on drop.
    remount: Option<String>,
    label: String,
}

// The IOKit objects are only used from the thread that owns the transport at a time.
unsafe impl Send for IoKitTransport {}

impl IoKitTransport {
    pub fn open(path: &str) -> Result<Self> {
        let service = find(path)?;
        let label = search_string(service, "BSD Name").unwrap_or_else(|| path.to_string());
        let mut t = IoKitTransport { service, plugin: null_mut(), device: null_mut(), remount: None, label };
        unsafe {
            let mut score = 0;
            let kr = IOCreatePlugInInterfaceForService(service, uuid(SCSI_TASK_DEVICE_USER_CLIENT_TYPE), uuid(CF_PLUGIN_INTERFACE), &mut t.plugin, &mut score);
            if kr != KERN_SUCCESS || t.plugin.is_null() {
                return Err(ScsiError::Io(std::io::Error::other(format!("cannot open the SCSI task user client ({kr:#x})"))));
            }
            let mut dev: *mut c_void = null_mut();
            let hr = ((**t.plugin).base.query_interface)(t.plugin as *mut c_void, CFUUIDGetUUIDBytes(uuid(SCSI_TASK_DEVICE_INTERFACE)), &mut dev);
            if hr != 0 || dev.is_null() {
                return Err(ScsiError::Io(std::io::Error::other(format!("no SCSITaskDeviceInterface ({hr:#x})"))));
            }
            t.device = dev as *mut *mut ScsiTaskDeviceInterface;
            let mut kr = ((**t.device).obtain_exclusive_access)(t.device as *mut c_void);
            if kr == IO_RETURN_BUSY
                && let Some(bsd) = search_string(service, "BSD Name")
                && diskutil("unmountDisk", &bsd)
            {
                t.remount = Some(bsd);
                kr = ((**t.device).obtain_exclusive_access)(t.device as *mut c_void);
            }
            if kr != 0 {
                return Err(ScsiError::Io(std::io::Error::other(format!(
                    "cannot get exclusive access to the drive ({kr:#x}); close other programs using the disc"
                ))));
            }
        }
        Ok(t)
    }
}

impl Drop for IoKitTransport {
    fn drop(&mut self) {
        unsafe {
            if !self.device.is_null() {
                ((**self.device).release_exclusive_access)(self.device as *mut c_void);
                ((**self.device).base.release)(self.device as *mut c_void);
            }
            if !self.plugin.is_null() {
                IODestroyPlugInInterface(self.plugin);
            }
            IOObjectRelease(self.service);
        }
        if let Some(bsd) = &self.remount {
            diskutil("mountDisk", bsd);
        }
    }
}

impl DriveTransport for IoKitTransport {
    fn execute(&mut self, cdb: &[u8], dir: DataDir, buf: &mut [u8], timeout: Duration) -> Result<CommandResult> {
        unsafe {
            let task = ((**self.device).create_scsi_task)(self.device as *mut c_void);
            if task.is_null() {
                return Err(ScsiError::Io(std::io::Error::other("cannot create a SCSI task")));
            }
            let this = task as *mut c_void;
            let mut run = || -> Result<CommandResult> {
                let mut cdb_copy = cdb.to_vec();
                let kr = ((**task).set_command_descriptor_block)(this, cdb_copy.as_mut_ptr(), cdb_copy.len() as u8);
                if kr != 0 {
                    return Err(ScsiError::Io(std::io::Error::other(format!("SetCommandDescriptorBlock failed ({kr:#x})"))));
                }
                let direction = match dir {
                    DataDir::None => NO_DATA_TRANSFER,
                    DataDir::Out => FROM_INITIATOR_TO_TARGET,
                    DataDir::In => FROM_TARGET_TO_INITIATOR,
                };
                let len = if dir == DataDir::None { 0 } else { buf.len() as u64 };
                let mut range = IoVirtualRange { address: buf.as_mut_ptr() as u64, length: len };
                let kr = ((**task).set_scatter_gather_entries)(this, &mut range, if len == 0 { 0 } else { 1 }, len, direction);
                if kr != 0 {
                    return Err(ScsiError::Io(std::io::Error::other(format!("SetScatterGatherEntries failed ({kr:#x})"))));
                }
                ((**task).set_timeout_duration)(this, timeout.as_millis().min(u32::MAX as u128) as u32);
                let mut sense = [0u8; 18];
                let mut status = 0u32;
                let mut transferred = 0u64;
                let kr = ((**task).execute_task_sync)(this, &mut sense, &mut status, &mut transferred);
                if kr != 0 {
                    return Err(ScsiError::Io(std::io::Error::other(format!("ExecuteTaskSync failed ({kr:#x})"))));
                }
                Ok(CommandResult {
                    status: status as u8,
                    sense: if status as u8 == crate::STATUS_CHECK_CONDITION { Sense::parse(&sense) } else { None },
                    transferred: transferred as usize,
                })
            };
            let result = run();
            ((**task).base.release)(this);
            result
        }
    }

    fn lock_exclusive(&mut self) -> Result<()> {
        // Exclusive access is taken when the drive is opened; no other program can use it.
        Ok(())
    }

    fn device_name(&self) -> Option<String> {
        Some(format!("/dev/{} (IOKit SCSITaskDeviceInterface)", self.label))
    }
}
