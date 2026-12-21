//! A sound file of the user's as 48 kHz stereo: WAV is read here, everything
//! else (MP3, AAC, WMA, FLAC) by the decoders of Windows' Media Foundation.
//! Its DLLs are loaded when a file needs them: Windows N has none, and the
//! menu must start there too.

use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSourceReader, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_FIRST_AUDIO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR,
    MFAudioFormat_Float, MFMediaType_Audio,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HRESULT, HSTRING, Interface, PCSTR, s, w};

pub const RATE: u32 = 48000;
/// An interface sound is short: what is longer is cut here.
const SECONDS: usize = 10;
const LARGEST: u64 = 64 << 20;

type Samples = Vec<[f32; 2]>;

/// The file's sound, None when it cannot be read.
pub fn load(path: &str) -> Option<Samples> {
    let size = std::fs::metadata(path).ok()?.len();
    if size == 0 || size > LARGEST {
        return None;
    }
    let mut own = if path.to_lowercase().ends_with(".wav") {
        std::fs::read(path).ok().and_then(|b| wav(&b))
    } else {
        None
    };
    if own.is_none() {
        own = system(path);
    }
    let (samples, rate) = own.filter(|(s, rate)| !s.is_empty() && *rate > 0)?;
    let mut out = resample(samples, rate);
    out.truncate(RATE as usize * SECONDS);
    // The end of a cut sound does not click.
    let n = out.len();
    for (i, s) in out.iter_mut().rev().take(480.min(n)).enumerate() {
        let k = i as f32 / 480.0;
        *s = [s[0] * k, s[1] * k];
    }
    Some(out)
}

fn resample(src: Samples, rate: u32) -> Samples {
    if rate == RATE {
        return src;
    }
    let by = rate as f64 / RATE as f64;
    let n = ((src.len() as f64 / by) as usize).min(RATE as usize * SECONDS);
    (0..n)
        .map(|i| {
            let at = i as f64 * by;
            let (a, k) = (at as usize, at.fract() as f32);
            let (a, b) = (src[a.min(src.len() - 1)], src[(a + 1).min(src.len() - 1)]);
            [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k]
        })
        .collect()
}

/// Interleaved channels as left and right: one is both, more give the first two.
fn stereo(values: impl Iterator<Item = f32>, channels: usize) -> Samples {
    let all: Vec<f32> = values.collect();
    all.chunks_exact(channels.max(1))
        .map(|c| [c[0], *c.get(1).unwrap_or(&c[0])])
        .collect()
}

fn wav(bytes: &[u8]) -> Option<(Samples, u32)> {
    let word = |b: &[u8], i: usize| b.get(i..i + 2).map(|v| u16::from_le_bytes([v[0], v[1]]));
    let long = |b: &[u8], i: usize| {
        b.get(i..i + 4)
            .map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]))
    };
    if bytes.get(..4)? != b"RIFF" || bytes.get(8..12)? != b"WAVE" {
        return None;
    }
    let (mut at, mut format) = (12, None);
    while let Some(size) = long(bytes, at + 4) {
        let name = &bytes[at..at + 4];
        let end = (at + 8).saturating_add(size as usize).min(bytes.len());
        let body = &bytes[at + 8..end];
        if name == b"fmt " {
            let mut tag = word(body, 0)?;
            if tag == 0xFFFE {
                tag = word(body, 24)?;
            }
            format = Some((
                tag,
                word(body, 2)? as usize,
                long(body, 4)?,
                word(body, 14)?,
            ));
        } else if name == b"data" {
            let (tag, channels, rate, bits) = format?;
            let samples = match (tag, bits) {
                (1, 8) => stereo(body.iter().map(|v| (*v as f32 - 128.0) / 128.0), channels),
                (1, 16) => stereo(
                    body.as_chunks::<2>()
                        .0
                        .iter()
                        .map(|v| i16::from_le_bytes(*v) as f32 / 32768.0),
                    channels,
                ),
                (1, 24) => stereo(
                    body.as_chunks::<3>()
                        .0
                        .iter()
                        .map(|v| i32::from_le_bytes([0, v[0], v[1], v[2]]) as f32 / 2147483648.0),
                    channels,
                ),
                (1, 32) => stereo(
                    body.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|v| i32::from_le_bytes(*v) as f32 / 2147483648.0),
                    channels,
                ),
                (3, 32) => stereo(
                    body.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|v| f32::from_le_bytes(*v)),
                    channels,
                ),
                _ => return None,
            };
            return Some((samples, rate));
        }
        at = end + (size as usize & 1);
    }
    None
}

/// Whatever Windows can decode.
fn system(path: &str) -> Option<(Samples, u32)> {
    type Startup = unsafe extern "system" fn(u32, u32) -> HRESULT;
    type Shutdown = unsafe extern "system" fn() -> HRESULT;
    type NewType = unsafe extern "system" fn(*mut *mut std::ffi::c_void) -> HRESULT;
    type Open = unsafe extern "system" fn(
        *const u16,
        *mut std::ffi::c_void,
        *mut *mut std::ffi::c_void,
    ) -> HRESULT;
    /// MF_VERSION, MFSTARTUP_NOSOCKET.
    const VERSION: (u32, u32) = (0x0002_0070, 1);
    unsafe {
        let (platform, reader) = (
            LoadLibraryW(w!("mfplat.dll")).ok()?,
            LoadLibraryW(w!("mfreadwrite.dll")).ok()?,
        );
        let find = |module, name: PCSTR| GetProcAddress(module, name);
        let startup: Startup = std::mem::transmute(find(platform, s!("MFStartup"))?);
        let shutdown: Shutdown = std::mem::transmute(find(platform, s!("MFShutdown"))?);
        let new_type: NewType = std::mem::transmute(find(platform, s!("MFCreateMediaType"))?);
        let open: Open = std::mem::transmute(find(reader, s!("MFCreateSourceReaderFromURL"))?);
        let com = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let mut out = None;
        if startup(VERSION.0, VERSION.1).is_ok() {
            let url = HSTRING::from(path);
            let decode = || -> Option<(Samples, u32)> {
                let mut raw = std::ptr::null_mut();
                open(url.as_ptr(), std::ptr::null_mut(), &mut raw)
                    .ok()
                    .ok()?;
                let source = IMFSourceReader::from_raw(raw);
                let mut raw = std::ptr::null_mut();
                new_type(&mut raw).ok().ok()?;
                let want = IMFMediaType::from_raw(raw);
                want.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ok()?;
                want.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float).ok()?;
                let stream = MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32;
                source
                    .SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)
                    .ok()?;
                source.SetStreamSelection(stream, true).ok()?;
                source.SetCurrentMediaType(stream, None, &want).ok()?;
                let given: IMFAttributes = source.GetCurrentMediaType(stream).ok()?.cast().ok()?;
                let channels = given.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).ok()? as usize;
                let rate = given.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).ok()?;
                let mut values: Vec<f32> = Vec::new();
                while values.len() < rate as usize * channels * SECONDS {
                    let (mut flags, mut sample) = (0u32, None);
                    source
                        .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                        .ok()?;
                    if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
                        return None;
                    }
                    if let Some(sample) = sample {
                        let buffer = sample.ConvertToContiguousBuffer().ok()?;
                        let (mut data, mut size) = (std::ptr::null_mut(), 0u32);
                        buffer.Lock(&mut data, None, Some(&mut size)).ok()?;
                        let bytes = std::slice::from_raw_parts(data, size as usize);
                        values.extend(
                            bytes
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .map(|v| f32::from_le_bytes(*v)),
                        );
                        let _ = buffer.Unlock();
                    }
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                        break;
                    }
                }
                Some((stereo(values.into_iter(), channels), rate))
            };
            out = decode();
            let _ = shutdown();
        }
        if com {
            CoUninitialize();
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Half a second of a 1 kHz tone, louder on the left.
    fn file(rate: u32, channels: u16) -> Vec<u8> {
        let mut data = Vec::new();
        for i in 0..rate / 2 {
            let v = (i as f64 * 1000.0 / rate as f64 * std::f64::consts::TAU).sin();
            for c in 0..channels {
                data.extend_from_slice(&((v * 16000.0 / (c + 1) as f64) as i16).to_le_bytes());
            }
        }
        let align = channels * 2;
        let mut out = b"RIFF".to_vec();
        out.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt \x10\0\0\0\x01\0");
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * align as u32).to_le_bytes());
        out.extend_from_slice(&align.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(&data);
        out
    }

    fn peak(s: &Samples, c: usize) -> f32 {
        s.iter().fold(0.0, |m, v| m.max(v[c].abs()))
    }

    #[test]
    fn reads_wav() {
        for (rate, channels) in [(22050, 1), (48000, 2), (44100, 2)] {
            let (s, r) = wav(&file(rate, channels)).unwrap();
            assert_eq!(r, rate);
            let s = resample(s, r);
            assert!((s.len() as i64 - 24000).abs() < 3, "{}", s.len());
            assert!((peak(&s, 0) - 0.488).abs() < 0.01);
            assert!((peak(&s, 1) - if channels == 1 { 0.488 } else { 0.244 }).abs() < 0.01);
        }
        assert!(wav(b"RIFF\0\0\0\0WAVEfmt ").is_none());
        assert!(wav(&file(48000, 2)[..50]).is_some_and(|(s, _)| s.len() == 1));
    }

    /// The same file by Media Foundation, and files that are no sound.
    #[test]
    fn reads_what_windows_reads() {
        let dir = std::env::temp_dir().join(format!("cycles-ui-audio-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (tone, text) = (dir.join("tone.wav"), dir.join("text.mp3"));
        std::fs::write(&tone, file(44100, 2)).unwrap();
        std::fs::write(&text, "not a sound").unwrap();
        let path = tone.to_string_lossy().into_owned();
        let (s, rate) = system(&path).expect("Media Foundation");
        assert_eq!(rate, 44100);
        assert!((s.len() as i64 - 22050).abs() < 3 && (peak(&s, 0) - 0.488).abs() < 0.01);
        assert!(
            load(&path)
                .is_some_and(|s| (s.len() as i64 - 24000).abs() < 3 && s.last() == Some(&[0.0; 2]))
        );
        assert!(load(&text.to_string_lossy()).is_none());
        assert!(load(&dir.join("none.wav").to_string_lossy()).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
