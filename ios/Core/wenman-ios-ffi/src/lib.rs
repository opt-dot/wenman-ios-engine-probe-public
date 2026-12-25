//! iOS 专用 C ABI 桥接层。
//!
//! Swift 通过 `wenman_ios_ffi.h` 调用这里导出的 C 函数；
//! 真正的业务逻辑放在 `wenman-engine`，不要写进这个 crate。
//! 当前只暴露版本和问候函数，用于验证 FFI 打通；后续接口应向
//! 粗粒度、异步、可取消的方向扩展，避免大量小调用穿过 FFI。

use std::ffi::{CStr, CString};
use std::os::raw::c_char;

fn into_c_string(value: String) -> *mut c_char {
    CString::new(value)
        .unwrap_or_else(|_| {
            CString::new("wenman-engine: string contained NUL").expect("static C string")
        })
        .into_raw()
}

/// 返回堆分配的 UTF-8 字符串；调用方必须用
/// `wenman_engine_string_free` 释放。
#[no_mangle]
pub extern "C" fn wenman_engine_version() -> *mut c_char {
    into_c_string(wenman_engine::version_string())
}

/// 用 UTF-8 名字调用 Rust engine；返回堆分配字符串，调用方负责释放。
/// `name` 为 NULL 时按空字符串处理。
#[no_mangle]
pub extern "C" fn wenman_engine_greet(name: *const c_char) -> *mut c_char {
    let name = if name.is_null() {
        String::new()
    } else {
        // SAFETY: 调用方按 C ABI 传入以 NUL 结尾的字符串；这里只在该指针存活期间读取。
        unsafe { CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned()
    };
    into_c_string(wenman_engine::greet(&name))
}

/// 释放本库返回的 C 字符串。传入 NULL 安全。
#[no_mangle]
pub extern "C" fn wenman_engine_string_free(value: *mut c_char) {
    if value.is_null() {
        return;
    }
    // SAFETY: 只应传由本库 `CString::into_raw` 返回、且尚未释放的指针。
    unsafe {
        drop(CString::from_raw(value));
    }
}

/// Telegram 登录/频道检查的 JSON 命令入口。
///
/// 请求是 UTF-8 JSON，例如 `{"action":"configure",...}`；返回 JSON 字符串，
/// 调用方必须用 `wenman_engine_string_free` 释放。具体协议见
/// `wenman-engine/src/telegram.rs` 的 `invoke` 文档。
/// `request_json` 为 NULL 时返回 `{"ok":false,"error":"..."}`。
#[no_mangle]
pub extern "C" fn wenman_telegram_invoke(request_json: *const c_char) -> *mut c_char {
    let response = if request_json.is_null() {
        r#"{"ok":false,"error":"request_json is null"}"#.to_string()
    } else {
        // SAFETY: 调用方按 C ABI 传入以 NUL 结尾的请求字符串。
        let request = unsafe { CStr::from_ptr(request_json) }
            .to_string_lossy()
            .into_owned();
        wenman_engine::telegram::invoke(&request)
    };
    into_c_string(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(ptr: *mut c_char) -> String {
        assert!(!ptr.is_null());
        // SAFETY: 测试中只把本库返回、尚未释放的指针传进来。
        let value = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
        wenman_engine_string_free(ptr);
        value
    }

    #[test]
    fn version_round_trips_as_utf8() {
        assert_eq!(take(wenman_engine_version()), "wenman-engine 0.1.0");
    }

    #[test]
    fn greet_round_trips_and_preserves_utf8() {
        let name = CString::new("文漫 iOS").unwrap();
        assert_eq!(
            take(wenman_engine_greet(name.as_ptr())),
            "你好，文漫 iOS！来自 Rust 引擎"
        );
    }

    #[test]
    fn null_name_is_treated_as_empty() {
        assert_eq!(
            take(wenman_engine_greet(std::ptr::null())),
            "你好，文漫！来自 Rust 引擎"
        );
    }

    #[test]
    fn freeing_null_is_safe() {
        wenman_engine_string_free(std::ptr::null_mut());
    }
}
