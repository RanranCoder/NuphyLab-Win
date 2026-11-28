// MP4 encoding for Instant Replay (Windows port of ReplayEncoder via Media
// Foundation): one H.264 Sink Writer per save, RGB32 frames in, MP4 file out.
// The ring buffer stores JPEGs (memory bound); the save path decodes them
// back to BGRA and hands them here — a 15 s clip encodes in a couple of
// seconds, which the UI covers with the "Saving…" state.
use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::{
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFCreateSinkWriterFromURL, MFMediaType_Video,
    MFShutdown, MFStartup, MFVideoFormat_H264, MFVideoFormat_RGB32, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MFVideoInterlace_Progressive,
    IMFSample, MF_VERSION,
};

/// One decoded capture frame in BGRA byte order (MF RGB32 layout).
pub struct EncodedFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Sample timestamp in 100 ns units for frame `index` at `fps`.
pub fn frame_time_hns(index: u64, fps: u32) -> i64 {
    (index as i64) * 10_000_000i64 / fps.max(1) as i64
}

/// Encodes uniform-size BGRA frames to an H.264 MP4 file. Returns an error
/// message (Chinese, UI-facing) instead of a raw HRESULT.
pub fn encode_h264(frames: &[EncodedFrame], fps: u32, bitrate: u32, path: &Path) -> Result<(), String> {
    let Some(first) = frames.first() else {
        return Err("正在准备第一帧，请稍后再保存。".into());
    };
    let (width, height) = (first.width, first.height);
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        return Err("保存失败。画面尺寸无效。".into());
    }
    unsafe {
        MFStartup(MF_VERSION, 0).map_err(hresult("多媒体组件初始化失败"))?;
        let result = encode_locked(frames, fps, bitrate, path, width, height);
        let _ = MFShutdown();
        result
    }
}

unsafe fn hresult(what: &'static str) -> impl Fn(windows::core::Error) -> String + 'static {
    move |error| format!("{what}（{error}）")
}

unsafe fn encode_locked(
    frames: &[EncodedFrame],
    fps: u32,
    bitrate: u32,
    path: &Path,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let wide_path: Vec<u16> = path
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let writer = MFCreateSinkWriterFromURL(PCWSTR(wide_path.as_ptr()), None, None).map_err(hresult("无法创建视频文件"))?;

    // Output stream: H.264 in an MP4 container.
    let output = media_type(&MFVideoFormat_H264, width, height, fps, bitrate.max(1_000_000))
        .map_err(hresult("视频编码配置失败"))?;
    let stream = writer.AddStream(&output).map_err(hresult("视频编码配置失败"))?;
    // Input: uncompressed RGB32 frames (MF converts internally).
    let input = media_type(&MFVideoFormat_RGB32, width, height, fps, bitrate).map_err(hresult("视频编码配置失败"))?;
    writer
        .SetInputMediaType(stream, &input, None)
        .map_err(hresult("视频编码配置失败"))?;
    writer.BeginWriting().map_err(hresult("视频编码器未能启动"))?;

    let frame_bytes = (width as usize) * (height as usize) * 4;
    let duration = frame_time_hns(1, fps);
    for (index, frame) in frames.iter().enumerate() {
        if frame.bgra.len() < frame_bytes {
            return Err("保存失败。帧数据不完整。".into());
        }
        let sample = push_frame(&frame.bgra, frame_time_hns(index as u64, fps), duration)?;
        writer.WriteSample(stream, &sample).map_err(hresult("视频帧写入失败"))?;
    }
    writer.Finalize().map_err(hresult("视频文件收尾失败"))?;
    Ok(())
}

unsafe fn media_type(
    subtype: &windows::core::GUID,
    width: u32,
    height: u32,
    fps: u32,
    bitrate: u32,
) -> Result<windows::Win32::Media::MediaFoundation::IMFMediaType, windows::core::Error> {
    let media_type = MFCreateMediaType()?;
    media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    media_type.SetGUID(&MF_MT_SUBTYPE, subtype)?;
    media_type.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
    media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    media_type.SetUINT64(&MF_MT_FRAME_SIZE, ((width as u64) << 32) | height as u64)?;
    media_type.SetUINT64(&MF_MT_FRAME_RATE, ((fps as u64) << 32) | 1)?;
    Ok(media_type)
}

unsafe fn push_frame(bgra: &[u8], time: i64, duration: i64) -> Result<IMFSample, String> {
    let buffer = MFCreateMemoryBuffer(bgra.len() as u32).map_err(hresult("视频帧缓冲失败"))?;
    {
        let mut data = std::ptr::null_mut::<u8>();
        let mut maximum = 0u32;
        let mut current = 0u32;
        buffer
            .Lock(&mut data, Some(&mut maximum), Some(&mut current))
            .map_err(hresult("视频帧缓冲失败"))?;
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), data, bgra.len());
        buffer.Unlock().map_err(hresult("视频帧缓冲失败"))?;
        // The writer validates the filled length explicitly (official sample
        // flow — without this WriteSample rejects the buffer).
        buffer.SetCurrentLength(bgra.len() as u32).map_err(hresult("视频帧缓冲失败"))?;
    }
    let sample = MFCreateSample().map_err(hresult("视频帧组装失败"))?;
    sample.AddBuffer(&buffer).map_err(hresult("视频帧组装失败"))?;
    sample.SetSampleTime(time).map_err(hresult("视频帧组装失败"))?;
    sample.SetSampleDuration(duration).map_err(hresult("视频帧组装失败"))?;
    Ok(sample)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real Media Foundation round trip: 20 synthetic frames → MP4 on disk.
    /// Uses the in-box Microsoft H.264 encoder (CPU MFT, no GPU needed).
    #[test]
    fn encodes_a_synthetic_clip_to_a_real_mp4() {
        let (width, height) = (64u32, 48u32);
        let mut frames: Vec<EncodedFrame> = Vec::new();
        for index in 0..20u32 {
            let mut bgra = Vec::with_capacity((width * height * 4) as usize);
            for y in 0..height {
                for x in 0..width {
                    let value = ((x + index * 4) % 256) as u8;
                    bgra.extend_from_slice(&[value, (index * 10 % 256) as u8, (y % 256) as u8, 255]);
                }
            }
            frames.push(EncodedFrame { bgra, width, height });
        }
        let dir = std::env::temp_dir().join("replay-mp4-test");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("clip-test.mp4");
        let outcome = encode_h264(&frames, 10, 1_000_000, &path);
        let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        let _ = std::fs::remove_file(&path);
        assert!(outcome.is_ok(), "encode failed: {outcome:?}");
        assert!(size > 0, "the MP4 has content");
    }

    #[test]
    fn rejects_odd_geometry_and_empty_input() {
        let frames = vec![EncodedFrame { bgra: vec![0; 62 * 47 * 4], width: 62, height: 47 }];
        assert!(encode_h264(&frames, 10, 1_000_000, &std::env::temp_dir().join("replay-odd.mp4")).is_err());
        assert!(encode_h264(&[], 10, 1_000_000, &std::env::temp_dir().join("replay-empty.mp4")).is_err());
    }
}
