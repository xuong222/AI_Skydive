//! Spoken `say` replies. SAPI speaks on the window thread. Esc twice purges
//! the queue, so a reply stops at once.

#[cfg(windows)]
pub struct Speaker {
    voice: windows::Win32::Media::Speech::ISpVoice,
}

#[cfg(windows)]
impl Speaker {
    pub fn new() -> Result<Self, String> {
        use windows::Win32::Media::Speech::{ISpVoice, SpVoice};
        use windows::Win32::System::Com::{CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx};
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let voice: ISpVoice = CoCreateInstance(&SpVoice, None, CLSCTX_ALL).map_err(|e| format!("speech: {}", e.message()))?;
            Ok(Speaker { voice })
        }
    }

    pub fn say(&self, text: &str) -> Result<(), String> {
        use windows::Win32::Media::Speech::{SPF_ASYNC, SPF_IS_NOT_XML, SPF_PURGEBEFORESPEAK};
        use windows::core::PCWSTR;
        let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let flags = (SPF_ASYNC.0 | SPF_IS_NOT_XML.0 | SPF_PURGEBEFORESPEAK.0) as u32;
            self.voice.Speak(PCWSTR(wide.as_ptr()), flags, None).map_err(|e| format!("speech: {}", e.message()))
        }
    }

    pub fn stop(&self) -> Result<(), String> {
        use windows::Win32::Media::Speech::SPF_PURGEBEFORESPEAK;
        use windows::core::w;
        unsafe {
            self.voice.Speak(w!(""), SPF_PURGEBEFORESPEAK.0 as u32, None).map_err(|e| format!("speech: {}", e.message()))
        }
    }
}

#[cfg(not(windows))]
pub struct Speaker;

#[cfg(not(windows))]
impl Speaker {
    pub fn new() -> Result<Self, String> {
        Err("speech is only available on Windows".into())
    }
    pub fn say(&self, _text: &str) -> Result<(), String> {
        Err("speech is only available on Windows".into())
    }
    pub fn stop(&self) -> Result<(), String> {
        Ok(())
    }
}
