use std::{
    ffi::c_void,
    panic::{self, PanicHookInfo},
    sync::{Mutex, Once},
};

pub type WGPUNukPanicCallback = Option<
    unsafe extern "C" fn(
        message: *const u8,
        message_len: usize,
        file: *const u8,
        file_len: usize,
        line: u32,
        column: u32,
        userdata: *mut c_void,
    ),
>;

struct Callback {
    callback: WGPUNukPanicCallback,
    userdata: *mut c_void,
}
unsafe impl Send for Callback {}

static CALLBACK: Mutex<Callback> = Mutex::new(Callback {
    callback: None,
    userdata: std::ptr::null_mut(),
});
static INSTALL_HOOK: Once = Once::new();

#[no_mangle]
pub unsafe extern "C" fn wgpuNukSetPanicCallback(
    callback: WGPUNukPanicCallback,
    userdata: *mut c_void,
) {
    if let Ok(mut current) = CALLBACK.lock() {
        *current = Callback { callback, userdata };
    }
    INSTALL_HOOK.call_once(|| {
        let previous = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            forward(info);
            previous(info);
        }));
    });
}

fn forward(info: &PanicHookInfo) {
    let (callback, userdata) = match CALLBACK.try_lock() {
        Ok(current) => match current.callback {
            Some(callback) => (callback, current.userdata),
            None => return,
        },
        Err(_) => return,
    };

    let payload = info.payload();
    let message = if let Some(s) = payload.downcast_ref::<&str>() {
        s
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.as_str()
    } else {
        "Box<dyn Any>"
    };
    let (file, line, column) = info
        .location()
        .map_or(("unknown", 0, 0), |l| (l.file(), l.line(), l.column()));

    unsafe {
        callback(
            message.as_ptr(),
            message.len(),
            file.as_ptr(),
            file.len(),
            line,
            column,
            userdata,
        );
    }
}
