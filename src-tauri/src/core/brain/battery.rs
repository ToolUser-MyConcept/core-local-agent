//! 鼠标/键盘电量：读 Windows 设备属性 DEVPKEY_Device_BatteryLife
//! （{104ea319-6ee2-4701-bd47-8ddbf425bbe5} 2，蓝牙外设在系统
//! 设置里显示的电量就是它）。SetupAPI 枚举在场设备，按设备类/
//! 名称归到鼠标或键盘；读不到如实返回 null（界面显示「不可用」），
//! 绝不造假。2.4G 接收器类外设若不向系统上报电量，同样不可用。

use serde_json::{json, Value};

// Keep SetupAPI off the UI thread, with one poller shared by all panels.
pub fn batteries_cached() -> Value {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<Value>> = OnceLock::new();
    let cache=CACHE.get_or_init(||Mutex::new(json!({"mouse":{"status":"checking","percent":null,"name":""},"keyboard":{"status":"checking","percent":null,"name":""}})));
    static START: std::sync::Once = std::sync::Once::new();
    START.call_once(|| {
        std::thread::spawn(move || loop {
            *cache.lock().unwrap() = read_batteries();
            std::thread::sleep(std::time::Duration::from_secs(3));
        });
    });
    cache.lock().unwrap().clone()
}

/// {mouse: {percent, name} | null, keyboard: ...}
pub fn read_batteries() -> Value {
    #[cfg(windows)]
    {
        win::read()
    }
    #[cfg(not(windows))]
    {
        json!({"mouse": {"percent": null, "name": "", "status": "not_connected"}, "keyboard": {"percent": null, "name": "", "status": "not_connected"}})
    }
}

/// 归类：设备类 Mouse/Keyboard 优先，名称关键词兜底（蓝牙设备类
/// 常是 Bluetooth，靠 FriendlyName 里的 mouse/keyboard 等词）。
pub fn classify(class: &str, name: &str) -> Option<&'static str> {
    let c = class.to_ascii_lowercase();
    if c == "mouse" {
        return Some("mouse");
    }
    if c == "keyboard" {
        return Some("keyboard");
    }
    let n = name.to_ascii_lowercase();
    if n.contains("mouse") || name.contains("鼠标") {
        return Some("mouse");
    }
    if n.contains("keyboard") || name.contains("键盘") {
        return Some("keyboard");
    }
    None
}

#[cfg(windows)]
mod win {
    use super::classify;
    use serde_json::{json, Value};
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        d1: u32,
        d2: u16,
        d3: u16,
        d4: [u8; 8],
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DevPropKey {
        fmtid: Guid,
        pid: u32,
    }
    #[repr(C)]
    struct DevInfoData {
        cb_size: u32,
        class_guid: Guid,
        dev_inst: u32,
        reserved: usize,
    }

    const DIGCF_PRESENT: u32 = 0x2;

    const DEVPROP_TYPE_BYTE: u32 = 0x0003;
    const DEVPROP_TYPE_STRING: u32 = 0x0012;

    // DEVPKEY_Device_Class / FriendlyName：fmtid a45c254e-…，pid 9 / 14
    fn key_device(pid: u32) -> DevPropKey {
        DevPropKey {
            fmtid: Guid {
                d1: 0xa45c_254e,
                d2: 0xdf1c,
                d3: 0x4efd,
                d4: [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0],
            },
            pid,
        }
    }
    // DEVPKEY_Device_BatteryLife：104ea319-… pid 2，BYTE 百分比
    fn key_battery() -> DevPropKey {
        DevPropKey {
            fmtid: Guid {
                d1: 0x104e_a319,
                d2: 0x6ee2,
                d3: 0x4701,
                d4: [0xbd, 0x47, 0x8d, 0xdb, 0xf4, 0x25, 0xbb, 0xe5],
            },
            pid: 2,
        }
    }

    #[link(name = "setupapi")]
    extern "system" {
        fn SetupDiGetClassDevsW(
            class_guid: *const Guid,
            enumerator: *const u16,
            hwnd_parent: *mut c_void,
            flags: u32,
        ) -> isize;
        fn SetupDiEnumDeviceInfo(set: isize, index: u32, data: *mut DevInfoData) -> i32;
        fn SetupDiGetDevicePropertyW(
            set: isize,
            data: *mut DevInfoData,
            key: *const DevPropKey,
            prop_type: *mut u32,
            buffer: *mut u8,
            buffer_size: u32,
            required_size: *mut u32,
            flags: u32,
        ) -> i32;
        fn SetupDiDestroyDeviceInfoList(set: isize) -> i32;
    }

    fn prop_bytes(set: isize, data: &mut DevInfoData, key: &DevPropKey) -> Option<(u32, Vec<u8>)> {
        let mut ty = 0u32;
        let mut need = 0u32;
        unsafe {
            SetupDiGetDevicePropertyW(
                set,
                data,
                key,
                &mut ty,
                std::ptr::null_mut(),
                0,
                &mut need,
                0,
            );
        }
        if need == 0 || need > 8192 {
            return None;
        }
        let mut buf = vec![0u8; need as usize];
        let mut need2 = 0u32;
        let ok = unsafe {
            SetupDiGetDevicePropertyW(
                set,
                data,
                key,
                &mut ty,
                buf.as_mut_ptr(),
                need,
                &mut need2,
                0,
            )
        };
        if ok == 0 {
            return None;
        }
        buf.truncate(need2 as usize);
        Some((ty, buf))
    }

    fn prop_string(set: isize, data: &mut DevInfoData, key: &DevPropKey) -> String {
        match prop_bytes(set, data, key) {
            Some((ty, buf)) if ty == DEVPROP_TYPE_STRING => {
                let units: Vec<u16> = buf
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .take_while(|u| *u != 0)
                    .collect();
                String::from_utf16_lossy(&units)
            }
            _ => String::new(),
        }
    }

    #[link(name = "cfgmgr32")]
    extern "system" {
        fn CM_Get_Parent(parent: *mut u32, node: u32, flags: u32) -> u32;
        fn CM_Get_Device_IDW(node: u32, out: *mut u16, n: u32, flags: u32) -> u32;
        fn CM_Get_DevNode_Status(status: *mut u32, problem: *mut u32, node: u32, flags: u32)
            -> u32;
        fn CM_Get_DevNode_PropertyW(
            node: u32,
            key: *const DevPropKey,
            ty: *mut u32,
            out: *mut u8,
            n: *mut u32,
            flags: u32,
        ) -> u32;
    }
    fn node_property(node: u32, key: DevPropKey) -> Option<(u32, Vec<u8>)> {
        let mut buf = vec![0u8; 1024];
        let mut n = 1024;
        let mut ty = 0;
        if unsafe { CM_Get_DevNode_PropertyW(node, &key, &mut ty, buf.as_mut_ptr(), &mut n, 0) }
            != 0
        {
            return None;
        }
        buf.truncate(n as usize);
        Some((ty, buf))
    }
    fn bus_name(node: u32) -> Option<String> {
        let key = DevPropKey {
            fmtid: Guid {
                d1: 0x540b947e,
                d2: 0x8b40,
                d3: 0x45bc,
                d4: [0xa8, 0xa2, 0x6a, 0x0b, 0x89, 0x4c, 0xbd, 0xa2],
            },
            pid: 4,
        };
        let (ty, bytes) = node_property(node, key)?;
        if ty != DEVPROP_TYPE_STRING {
            return None;
        }
        let text = String::from_utf16_lossy(
            &bytes
                .chunks_exact(2)
                .map(|v| u16::from_le_bytes([v[0], v[1]]))
                .take_while(|v| *v != 0)
                .collect::<Vec<_>>(),
        );
        (!text.trim().is_empty()).then_some(text)
    }
    fn device(mut node: u32, kind: &str, mut name: String) -> Option<(u8, Value)> {
        let mut status = 0;
        let mut problem = 0;
        if unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) } != 0
            || status & 8 == 0
            || problem != 0
        {
            return None;
        }
        let mut battery = None;
        let mut external = false;
        let mut bus = None;
        for _ in 0..8 {
            let mut id = [0u16; 512];
            if unsafe { CM_Get_Device_IDW(node, id.as_mut_ptr(), 512, 0) } != 0 {
                break;
            }
            let id = String::from_utf16_lossy(&id).to_ascii_uppercase();
            if id.starts_with("USB\\ROOT")
                || id.starts_with("PCI\\")
                || id.starts_with("ACPI\\")
                || id.starts_with("ROOT\\")
            {
                break;
            }
            if id.starts_with("USB\\VID_")
                || id.starts_with("BTHENUM\\")
                || id.starts_with("BTHLEDEVICE\\")
                || id.starts_with("BTHLE\\")
            {
                external = true
            }
            if battery.is_none() {
                if let Some((DEVPROP_TYPE_BYTE, buf)) = node_property(node, key_battery()) {
                    battery = buf.first().copied().filter(|v| *v <= 100)
                }
            }
            if bus.is_none() {
                bus = bus_name(node);
            }
            if id.starts_with("BTHENUM\\DEV_")
                || id.starts_with("BTHLE\\DEV_")
                || (id.starts_with("USB\\VID_") && !id.contains("&MI_"))
            {
                break;
            }
            let mut parent = 0;
            if unsafe { CM_Get_Parent(&mut parent, node, 0) } != 0 {
                break;
            }
            node = parent;
        }
        if !external && battery.is_none() {
            return None;
        }
        if let Some(desc) = bus {
            name = desc
        }
        let score =
            1 + u8::from(classify("", &name) == Some(kind)) + 4 * u8::from(battery.is_some());
        Some((
            score,
            json!({"name":name,"percent":battery,"status":if battery.is_some(){"ok"}else{"connected_no_battery"}}),
        ))
    }
    fn read_kind(kind: &str, d1: u32) -> Value {
        let guid = Guid {
            d1,
            d2: 0xe325,
            d3: 0x11ce,
            d4: [0xbf, 0xc1, 0x08, 0x00, 0x2b, 0xe1, 0x03, 0x18],
        };
        let mut best = json!({"percent":null,"name":"","status":"not_connected"});
        let mut score = 0;
        unsafe {
            let set =
                SetupDiGetClassDevsW(&guid, std::ptr::null(), std::ptr::null_mut(), DIGCF_PRESENT);
            if set == -1 {
                best["status"] = json!("unavailable");
                return best;
            }
            for i in 0..1024 {
                let mut d = DevInfoData {
                    cb_size: std::mem::size_of::<DevInfoData>() as u32,
                    class_guid: guid,
                    dev_inst: 0,
                    reserved: 0,
                };
                if SetupDiEnumDeviceInfo(set, i, &mut d) == 0 {
                    break;
                }
                let mut name = prop_string(set, &mut d, &key_device(14));
                if name.is_empty() {
                    name = prop_string(set, &mut d, &key_device(2));
                }
                if let Some((rank, value)) = device(d.dev_inst, kind, name) {
                    if rank > score {
                        score = rank;
                        best = value;
                    }
                }
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        best
    }
    pub fn read() -> Value {
        json!({"mouse":read_kind("mouse",0x4d36e96f),"keyboard":read_kind("keyboard",0x4d36e96b)})
    }
}
#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn classify_by_class_and_name() {
        assert_eq!(classify("Mouse", "HID-compliant mouse"), Some("mouse"));
        assert_eq!(
            classify("Keyboard", "HID Keyboard Device"),
            Some("keyboard")
        );
        assert_eq!(classify("Bluetooth", "MX Master Mouse"), Some("mouse"));
        assert_eq!(classify("Bluetooth", "无线键盘 K380"), Some("keyboard"));
        assert_eq!(classify("Bluetooth", "Baseus Bowie M2s"), None);
        assert_eq!(classify("Battery", "Microsoft ACPI Battery"), None);
    }
}
