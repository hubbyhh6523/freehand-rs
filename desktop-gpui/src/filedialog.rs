//! The Windows file picker for pictures, filtered to the types Freehand can send.

use std::path::PathBuf;

use gpui::Window;

/// The raw window handle of the app window, for owning a native dialog.
pub fn owner_handle(window: &Window) -> Option<isize> {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let handle = HasWindowHandle::window_handle(window).ok()?;
        match handle.as_raw() {
            RawWindowHandle::Win32(win32) => Some(win32.hwnd.get()),
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        let _ = window;
        None
    }
}

/// Asks for one or more images. `None` means the person closed the dialog.
#[cfg(windows)]
pub fn pick_images(owner: Option<isize>) -> Result<Option<Vec<PathBuf>>, String> {
    use windows::core::{w, HRESULT};
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
    use windows::Win32::UI::Shell::{
        FileOpenDialog, IFileOpenDialog, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST,
        FOS_FORCEFILESYSTEM, SIGDN_FILESYSPATH,
    };

    struct Apartment(bool);
    impl Drop for Apartment {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    // This runs on its own STA thread, like GPUI's own native dialogs.
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let _apartment = Apartment(initialized);
    let dialog: IFileOpenDialog = unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL) }
        .map_err(|error| format!("Could not open the image picker: {error}"))?;
    let types = [COMDLG_FILTERSPEC {
        pszName: w!("Images (PNG, JPEG, GIF, WebP)"),
        pszSpec: w!("*.png;*.jpg;*.jpeg;*.gif;*.webp"),
    }];
    unsafe {
        dialog
            .SetOptions(FOS_FILEMUSTEXIST | FOS_ALLOWMULTISELECT | FOS_FORCEFILESYSTEM)
            .and_then(|()| dialog.SetFileTypes(&types))
            .map_err(|error| format!("Could not set up the image picker: {error}"))?;
        let owner = owner.map(|raw| HWND(raw as *mut core::ffi::c_void));
        if let Err(error) = dialog.Show(owner) {
            if error.code() == HRESULT::from_win32(ERROR_CANCELLED.0) {
                return Ok(None);
            }
            return Err(format!("The image picker failed: {error}"));
        }
    }
    let results = unsafe { dialog.GetResults() }
        .map_err(|error| format!("Could not read the chosen images: {error}"))?;
    let count = unsafe { results.GetCount() }
        .map_err(|error| format!("Could not read the chosen images: {error}"))?;
    if count == 0 {
        return Ok(None);
    }
    let mut paths = Vec::with_capacity(count as usize);
    for index in 0..count {
        let item = unsafe { results.GetItemAt(index) }
            .map_err(|error| format!("Could not read a chosen image: {error}"))?;
        let display = unsafe { item.GetDisplayName(SIGDN_FILESYSPATH) }
            .map_err(|error| format!("Could not read a chosen image path: {error}"))?;
        let path = unsafe { display.to_string() }
            .map_err(|error| format!("Could not read a chosen image path: {error}"))?;
        paths.push(PathBuf::from(path));
    }
    Ok(Some(paths))
}

#[cfg(not(windows))]
pub fn pick_images(_owner: Option<isize>) -> Result<Option<Vec<PathBuf>>, String> {
    Err("The image picker is only available on Windows.".into())
}
