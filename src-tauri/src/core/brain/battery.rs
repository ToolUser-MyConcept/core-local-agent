//! 鼠标/键盘电量：读 Windows 设备属性 DEVPKEY_Device_BatteryLife
//! （{104ea319-6ee2-4701-bd47-8ddbf425bbe5} 2，蓝牙外设在系统
//! 设置里显示的电量就是它）。SetupAPI 枚举在场设备，按设备类/
//! 名称归到鼠标或键盘；读不到如实返回 null（界面显示「不可用」），
//! 绝不造假。2.4G 接收器类外设若不向系统上报电量，同样不可用。

use serde_json::{json, Value};

/// 60 秒缓存版：过期时后台线程刷新（SetupAPI 枚举不阻塞
/// 3 秒状态轮询），先返回旧值。
pub fn batteries_cached() -> Value {
    use std::sync::Mutex;
    static CACHE: Mutex<(f64, Option<Value>)> = Mutex::new((0.0, None));
    let now = super::store::now_ts();
    let mut slot = CACHE.lock().unwrap();
    if now - slot.0 > 60.0 {
        slot.0 = now; // 先占位防并发重复刷新
        std::thread::spawn(|| {
            let v = read_batteries();
            CACHE.lock().unwrap().1 = Some(v);
        });
    }
    slot.1
        .clone()
        .unwrap_or_else(|| json!({"mouse": {"percent": null, "name": "", "status": "not_connected"}, "keyboard": {"percent": null, "name": "", "status": "not_connected"}}))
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
    const DIGCF_ALLCLASSES: u32 = 0x4;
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
        fn SetupDiEnumDeviceInfo(
            set: isize,
            index: u32,
            data: *mut DevInfoData,
        ) -> i32;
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

    pub fn read() -> Value {
        // 三态：有电量 / 已连接但不报电量 / 暂未连接。
        // 只认带电量属性或蓝牙类外设——笔记本内置键盘/触控板
        // 不算「外接鼠标键盘已连接」（2026-12-16 用户确认口径）。
        let mut mouse: Value = json!({"percent": null, "name": "", "status": "not_connected"});
        let mut keyboard: Value = json!({"percent": null, "name": "", "status": "not_connected"});
        unsafe {
            let set = SetupDiGetClassDevsW(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                DIGCF_PRESENT | DIGCF_ALLCLASSES,
            );
            if set == -1 {
                return json!({"mouse": mouse, "keyboard": keyboard});
            }
            let mut idx = 0u32;
            loop {
                let mut data = DevInfoData {
                    cb_size: std::mem::size_of::<DevInfoData>() as u32,
                    class_guid: Guid { d1: 0, d2: 0, d3: 0, d4: [0; 8] },
                    dev_inst: 0,
                    reserved: 0,
                };
                if SetupDiEnumDeviceInfo(set, idx, &mut data) == 0 {
                    break;
                }
                idx += 1;
                let class = prop_string(set, &mut data, &key_device(9));
                let is_bluetooth = class.eq_ignore_ascii_case("bluetooth");
                let battery = prop_bytes(set, &mut data, &key_battery())
                    .filter(|(ty, buf)| *ty == DEVPROP_TYPE_BYTE && !buf.is_empty() && buf[0] <= 100)
                    .map(|(_, buf)| buf[0]);
                if battery.is_none() && !is_bluetooth {
                    continue;
                }
                let name = prop_string(set, &mut data, &key_device(14));
                let Some(kind) = classify(&class, &name) else { continue };
                let slot = if kind == "mouse" { &mut mouse } else { &mut keyboard };
                // 有电量的优先覆盖「已连接无电量」占位
                if slot["percent"].is_number() {
                    continue;
                }
                *slot = match battery {
                    Some(p) => json!({"percent": p, "name": name, "status": "ok"}),
                    None => json!({"percent": null, "name": name, "status": "connected_no_battery"}),
                };
            }
            SetupDiDestroyDeviceInfoList(set);
        }
        json!({"mouse": mouse, "keyboard": keyboard})
    }
}

#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn classify_by_class_and_name() {
        assert_eq!(classify("Mouse", "HID-compliant mouse"), Some("mouse"));
        assert_eq!(classify("Keyboard", "HID Keyboard Device"), Some("keyboard"));
        assert_eq!(classify("Bluetooth", "MX Master Mouse"), Some("mouse"));
        assert_eq!(classify("Bluetooth", "无线键盘 K380"), Some("keyboard"));
        assert_eq!(classify("Bluetooth", "Baseus Bowie M2s"), None);
        assert_eq!(classify("Battery", "Microsoft ACPI Battery"), None);
    }
}
