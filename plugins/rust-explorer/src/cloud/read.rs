//! What the program that syncs a file (OneDrive, …) says about it: the value behind Explorer's "Status" column. Slow (tens of ms
//! per file), so only for the worker thread; it reads no file content, a file that is only in the cloud stays there.
#![allow(unsafe_op_in_unsafe_fn)]
use super::Status;
use std::path::Path;
use windows::{
    Win32::{
        Foundation::PROPERTYKEY,
        System::{Com::{CoTaskMemFree, StructuredStorage::{PROPVARIANT, PropVariantToStringAlloc}}, Variant::VT_BLOB},
        UI::Shell::{IShellItem2, PropertiesSystem::{IPersistSerializedPropStorage, IPropertyStore, PSCreateMemoryPropertyStore}, SHCreateItemFromParsingName},
    },
    core::{GUID, HSTRING, Interface, Result},
};

const fn key(fmtid: u128, pid: u32) -> PROPERTYKEY { PROPERTYKEY { fmtid: GUID::from_u128(fmtid), pid } }
const UI_STATUS: PROPERTYKEY = key(0xe77e90df_6271_4f5b_834f_2dd1f245dda4, 2); // System.StorageProviderUIStatus
const STATE: PROPERTYKEY = key(0xe77e90df_6271_4f5b_834f_2dd1f245dda4, 3); // System.StorageProviderState
const CUSTOM: PROPERTYKEY = key(0xfceff153_e839_4cf3_a9e7_ea22832094b8, 120); // System.StorageProviderCustomStates
const PROVIDER: PROPERTYKEY = key(0xfceff153_e839_4cf3_a9e7_ea22832094b8, 119); // System.StorageProviderFullyQualifiedId
const VT_BYTES: u16 = 0x1011; // VT_VECTOR | VT_UI1

/// None: nobody syncs this file, or it is gone.
pub(super) unsafe fn status(path: &Path) -> Option<Status> {
    let item: IShellItem2 = SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()?;
    let store = unpack(&item.GetProperty(&UI_STATUS).ok()?)?;
    let state = text(&store, &STATE)?.parse().ok()?;
    let custom = store.GetValue(&CUSTOM).ok().and_then(|v| unpack(&v));
    let shared = custom.is_some_and(|c| {
        let ids = states(&c).unwrap_or_default();
        super::is_shared(&text(&c, &PROVIDER).unwrap_or_default(), &ids)
    });
    Some(Status { state, shared })
}

/// The numbers of the program's own states ("1", "1; 3"): System.ItemCustomState.StateList, found by its name.
unsafe fn states(store: &IPropertyStore) -> Option<String> {
    let mut k = PROPERTYKEY::default();
    windows::Win32::UI::Shell::PropertiesSystem::PSGetPropertyKeyFromName(windows::core::w!("System.ItemCustomState.StateList"), &mut k).ok()?;
    text(store, &k)
}

unsafe fn text(store: &IPropertyStore, k: &PROPERTYKEY) -> Option<String> {
    let v = store.GetValue(k).ok()?;
    if v.vt().0 == 0 { return None; }
    let p = PropVariantToStringAlloc(&v).ok()?;
    let s = p.to_string().ok();
    CoTaskMemFree(Some(p.0 as *const _));
    s
}

/// A property store packed into bytes.
unsafe fn unpack(v: &PROPVARIANT) -> Option<IPropertyStore> {
    if v.vt() != VT_BLOB && v.vt().0 != VT_BYTES { return None; }
    let b = v.Anonymous.Anonymous.Anonymous.blob; // a byte vector is laid out like a blob: the length, then the pointer
    if b.pBlobData.is_null() || b.cbSize == 0 { return None; }
    let open = || -> Result<IPropertyStore> {
        let mut p = std::ptr::null_mut();
        PSCreateMemoryPropertyStore(&IPersistSerializedPropStorage::IID, &mut p)?;
        let s = IPersistSerializedPropStorage::from_raw(p);
        s.SetPropertyStorage(std::mem::transmute_copy(&b.pBlobData), b.cbSize)?;
        s.cast()
    };
    open().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_nobody_syncs_has_no_status() {
        use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
        let got = std::thread::spawn(|| unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            (status(Path::new(r"C:\Windows")), status(Path::new(r"C:\no such folder\x")))
        }).join().unwrap();
        assert_eq!(got, (None, None));
    }
}
