//! Pasting into Microsoft Word through its automation interface.

use std::{mem::size_of, ptr};
use windows::core::{w, Interface, BSTR, GUID, PCWSTR};
use windows::Win32::Foundation::{
    DISP_E_PARAMNOTFOUND, HWND, RPC_E_CALL_REJECTED, RPC_E_SERVERCALL_RETRYLATER,
};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, IDispatch, COINIT_APARTMENTTHREADED, DISPATCH_FLAGS,
    DISPATCH_METHOD, DISPATCH_PROPERTYGET, DISPATCH_PROPERTYPUT, DISPPARAMS,
};
use windows::Win32::System::Ole::DISPID_PROPERTYPUT;
use windows::Win32::System::Variant::{
    VariantClear, VARIANT, VT_BSTR, VT_DISPATCH, VT_ERROR, VT_I4,
};
use windows::Win32::UI::Accessibility::AccessibleObjectFromWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetGUIThreadInfo, GA_PARENT, GUITHREADINFO,
    OBJID_NATIVEOM,
};

/// Word's selection in the focused document of `target`, or None when
/// `target` is not Word or its automation is unavailable. The apartment is
/// dropped after the selection.
fn selection(target: HWND) -> Option<(IDispatch, ComApartment)> {
    if !has_class(target, "OpusApp") {
        return None;
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetGUIThreadInfo(0, &mut info) }.ok()?;
    let mut pane = info.hwndFocus;
    while !pane.0.is_null() && pane != target && !has_class(pane, "_WwG") {
        pane = unsafe { GetAncestor(pane, GA_PARENT) };
    }
    if !has_class(pane, "_WwG") {
        return None;
    }

    unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }
        .ok()
        .ok()?;
    let com = ComApartment;
    unsafe {
        let mut raw = ptr::null_mut();
        AccessibleObjectFromWindow(pane, OBJID_NATIVEOM.0 as u32, &IDispatch::IID, &mut raw)
            .ok()?;
        if raw.is_null() {
            return None;
        }
        let window = IDispatch::from_raw(raw);
        let mut value = VARIANT::default();
        let got_selection = invoke(
            &window,
            w!("Selection"),
            DISPATCH_PROPERTYGET,
            &mut [],
            &mut [],
            Some(&mut value),
        )
        .is_ok();
        let selection = {
            let body = &*value.Anonymous.Anonymous;
            if got_selection && body.vt == VT_DISPATCH {
                (*body.Anonymous.pdispVal).clone()
            } else {
                None
            }
        };
        let _ = VariantClear(&mut value);
        Some((selection?, com))
    }
}

/// Pastes the HTML on the clipboard. Word's default keyboard paste can
/// merge heading styles into body text. Returns None when Word automation
/// is unavailable or failed, so the caller uses a normal clipboard paste,
/// and Some(false) when Word lost the focus.
pub fn paste_html(target: HWND) -> Option<bool> {
    let (selection, _com) = selection(target)?;
    unsafe {
        if GetForegroundWindow() != target {
            return Some(false);
        }
        // IDispatch reverses positional arguments. DataType is the fifth
        // PasteSpecial argument; the earlier four are optional.
        let mut args: [VARIANT; 5] = std::array::from_fn(|_| {
            let mut arg = VARIANT::default();
            let body = &mut *arg.Anonymous.Anonymous;
            body.vt = VT_ERROR;
            body.Anonymous.scode = DISP_E_PARAMNOTFOUND.0;
            arg
        });
        let data_type = &mut *args[0].Anonymous.Anonymous;
        data_type.vt = VT_I4;
        data_type.Anonymous.lVal = 10; // wdPasteHTML
        // A failed call pasted nothing, so the caller's Ctrl+V is safe.
        invoke(&selection, w!("PasteSpecial"), DISPATCH_METHOD, &mut args, &mut [], None)
            .is_ok()
            .then_some(true)
    }
}

/// Replaces Word's selection with plain text and puts the cursor after it,
/// without the clipboard or a keystroke. A keystroke sent while Word is
/// still coming to the front can arrive late or not at all. Word records
/// the change for its own Undo. Returns None when Word automation is
/// unavailable or failed, so the caller pastes instead.
pub fn insert_text(target: HWND, text: &str) -> Option<bool> {
    let (selection, _com) = selection(target)?;
    // Word separates paragraphs with a carriage return.
    let text = text.replace("\r\n", "\r").replace('\n', "\r");
    unsafe {
        let mut value = VARIANT::default();
        {
            let body = &mut *value.Anonymous.Anonymous;
            body.vt = VT_BSTR;
            body.Anonymous.bstrVal = std::mem::ManuallyDrop::new(BSTR::from(text.as_str()));
        }
        let mut put = [DISPID_PROPERTYPUT];
        let inserted = invoke(
            &selection,
            w!("Text"),
            DISPATCH_PROPERTYPUT,
            std::slice::from_mut(&mut value),
            &mut put,
            None,
        );
        let _ = VariantClear(&mut value);
        inserted.ok()?;
        // wdCollapseEnd: the cursor goes after the new text, as after a paste.
        let mut direction = VARIANT::default();
        {
            let body = &mut *direction.Anonymous.Anonymous;
            body.vt = VT_I4;
            body.Anonymous.lVal = 0;
        }
        let _ = invoke(
            &selection,
            w!("Collapse"),
            DISPATCH_METHOD,
            std::slice::from_mut(&mut direction),
            &mut [],
            None,
        );
        Some(true)
    }
}

fn has_class(hwnd: HWND, name: &str) -> bool {
    let mut class = [0; 32];
    let length = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
    class[..length].iter().copied().eq(name.encode_utf16())
}

/// Word rejects calls while it is busy, for instance right after it came to
/// the front, and asks to be called again.
unsafe fn invoke(
    dispatch: &IDispatch,
    name: PCWSTR,
    flags: DISPATCH_FLAGS,
    args: &mut [VARIANT],
    named: &mut [i32],
    result: Option<*mut VARIANT>,
) -> windows::core::Result<()> {
    let busy = [RPC_E_CALL_REJECTED, RPC_E_SERVERCALL_RETRYLATER];
    let mut attempts = 0;
    loop {
        let mut id = 0;
        let iid = GUID::zeroed();
        let outcome = dispatch.GetIDsOfNames(&iid, &name, 1, 0, &mut id).and_then(|()| {
            let params = DISPPARAMS {
                rgvarg: args.as_mut_ptr(),
                rgdispidNamedArgs: named.as_mut_ptr(),
                cArgs: args.len() as u32,
                cNamedArgs: named.len() as u32,
            };
            dispatch.Invoke(id, &iid, 0, flags, &params, result, None, None)
        });
        match outcome {
            Err(error) if busy.contains(&error.code()) && attempts < 20 => {
                attempts += 1;
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            outcome => return outcome,
        }
    }
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}
