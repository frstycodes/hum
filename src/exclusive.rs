//! Plays into VB-Cable in WASAPI exclusive mode.
//!
//! Screen shares (Discord's, for one) capture sound per app, from the Windows audio
//! engine: everything every app plays, whichever device it plays to. In shared mode,
//! Hum's stream into CABLE Input goes through that engine, so a screen share picks up
//! the voice even though it never reaches the speakers. An exclusive-mode stream skips
//! the engine and goes straight to the cable's driver, where that capture can't see it.
//! Apps still get the mic from CABLE Output as before.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    IAudioClient, IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HSTRING, PCWSTR};

use crate::server::{Shared, CABLE};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// The running exclusive stream; dropping it stops it.
pub struct Exclusive {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Exclusive {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Opens the render endpoint whose friendly name is `friendly` ("CABLE Input
/// (VB-Audio Virtual Cable)") exclusively and starts feeding it the cable lane.
/// Errors when Windows won't allow it (another app holds it, or exclusive control is
/// switched off for the device); the caller then falls back to shared mode.
pub fn open(friendly: &str, buf: Shared, lost: Arc<AtomicBool>) -> Result<Exclusive, String> {
    let id = endpoint_id(friendly).ok_or("no endpoint id for the cable")?;
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
    let st = stop.clone();
    let thread = thread::Builder::new()
        .name("hum-cable".into())
        .spawn(move || {
            let result = unsafe { render(&id, buf, lost, st, &ready_tx) };
            if let Err(e) = result {
                let _ = ready_tx.send(Err(e));
            }
        })
        .map_err(|e| e.to_string())?;
    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(())) => Ok(Exclusive { stop, thread: Some(thread) }),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            stop.store(true, Ordering::Relaxed);
            Err("the cable didn't start in time".into())
        }
    }
}

/// The endpoint id ("{0.0.0.00000000}.{guid}") of the active render device with this
/// friendly name, read from the audio endpoints' registry entries.
fn endpoint_id(friendly: &str) -> Option<String> {
    const RENDER: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render";
    const NAME: &str = "{a45c254e-df1c-4efd-8020-67d146a850e0},2";
    const DESC: &str = "{b3f8fa53-0004-438e-9003-51a46e139bfc},6";
    let root = windows_registry::LOCAL_MACHINE.open(RENDER).ok()?;
    for guid in root.keys().ok()? {
        let Ok(k) = root.open(&guid) else { continue };
        if k.get_u32("DeviceState").map_or(true, |s| s & 0xF != 1) {
            continue; // not active
        }
        let Ok(props) = k.open("Properties") else { continue };
        let (Ok(name), Ok(desc)) = (props.get_string(NAME), props.get_string(DESC)) else { continue };
        if format!("{name} ({desc})").eq_ignore_ascii_case(friendly) {
            return Some(format!("{{0.0.0.00000000}}.{guid}"));
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Kind {
    I16,
    I24In32,
    I32,
    F32,
}

impl Kind {
    fn bits(self) -> (u16, u16) {
        match self {
            Kind::I16 => (16, 16),
            Kind::I24In32 => (32, 24),
            Kind::I32 => (32, 32),
            Kind::F32 => (32, 32),
        }
    }
}

fn format(rate: u32, channels: u16, kind: Kind) -> WAVEFORMATEXTENSIBLE {
    let (container, valid) = kind.bits();
    let block = channels * container / 8;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: container,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: valid },
        dwChannelMask: if channels == 1 { 0x4 } else { 0x3 },
        SubFormat: if matches!(kind, Kind::F32) { SUBTYPE_FLOAT } else { SUBTYPE_PCM },
    }
}

/// The first format the device takes exclusively, most common first.
unsafe fn pick(client: &IAudioClient) -> Option<(WAVEFORMATEXTENSIBLE, Kind)> {
    for rate in [48000, 44100] {
        for channels in [2, 1] {
            for kind in [Kind::I16, Kind::F32, Kind::I24In32, Kind::I32] {
                let f = format(rate, channels, kind);
                if unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &f.Format, None) }.is_ok() {
                    return Some((f, kind));
                }
            }
        }
    }
    None
}

unsafe fn render(id: &str, buf: Shared, lost: Arc<AtomicBool>, stop: Arc<AtomicBool>, ready: &mpsc::Sender<Result<(), String>>) -> Result<(), String> {
    let err = |e: windows::core::Error| e.message().to_string();
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err)?;
        let device = enumerator.GetDevice(&HSTRING::from(id)).map_err(err)?;
        let mut client: IAudioClient = device.Activate(CLSCTX_ALL, None).map_err(err)?;
        let (fmt, kind) = pick(&client).ok_or("the cable takes no format in exclusive mode")?;
        let rate = fmt.Format.nSamplesPerSec;
        let channels = fmt.Format.nChannels as usize;
        let block = fmt.Format.nBlockAlign as usize;

        let mut period = 0i64;
        client.GetDevicePeriod(Some(&mut period), None).map_err(err)?;
        if let Err(e) = client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, period, &fmt.Format, None) {
            if e.code() != AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                return Err(err(e));
            }
            // the period has to match a whole buffer: ask, then start over with that
            let frames = client.GetBufferSize().map_err(err)?;
            period = (10_000_000.0 * frames as f64 / rate as f64 + 0.5) as i64;
            client = device.Activate(CLSCTX_ALL, None).map_err(err)?;
            client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, period, &fmt.Format, None).map_err(err)?;
        }
        let event = CreateEventW(None, false, false, PCWSTR::null()).map_err(err)?;
        client.SetEventHandle(event).map_err(err)?;
        let out: IAudioRenderClient = client.GetService().map_err(err)?;
        let frames = client.GetBufferSize().map_err(err)?;

        // start on silence
        let p = out.GetBuffer(frames).map_err(err)?;
        std::ptr::write_bytes(p, 0, frames as usize * block);
        out.ReleaseBuffer(frames, 0).map_err(err)?;
        client.Start().map_err(err)?;
        let _ = ready.send(Ok(()));

        let size = block / channels;
        while !stop.load(Ordering::Relaxed) {
            if WaitForSingleObject(event, 200) != WAIT_OBJECT_0 {
                continue;
            }
            let Ok(p) = out.GetBuffer(frames) else {
                lost.store(true, Ordering::Relaxed); // device gone or reset: reopen
                break;
            };
            {
                let mut b = buf.lock().unwrap();
                let phone_rate = b.rate;
                let step = phone_rate / rate as f32;
                let lane = &mut b.lanes[CABLE];
                for f in 0..frames as usize {
                    let v = lane.pull(phone_rate, step).clamp(-1.0, 1.0);
                    for c in 0..channels {
                        let at = p.add((f * channels + c) * size);
                        match kind {
                            Kind::I16 => (at as *mut i16).write_unaligned((v * 32767.0) as i16),
                            Kind::I24In32 => (at as *mut i32).write_unaligned(((v * 8_388_607.0) as i32) << 8),
                            Kind::I32 => (at as *mut i32).write_unaligned((v as f64 * 2_147_483_647.0) as i32),
                            Kind::F32 => (at as *mut f32).write_unaligned(v),
                        }
                    }
                }
            }
            if out.ReleaseBuffer(frames, 0).is_err() {
                lost.store(true, Ordering::Relaxed);
                break;
            }
        }
        let _ = client.Stop();
        let _ = CloseHandle(event);
        CoUninitialize();
    }
    Ok(())
}
