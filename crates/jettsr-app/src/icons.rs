//! Embedded PNG icon decoders for the native Windows taskbar icon, tray icon, and UI brand mark.

use anyhow::{Context, Result};

const ICON_64_PNG: &[u8] = include_bytes!("../../../assets/jettsr_icon_64.png");
const ICON_32_IDLE_PNG: &[u8] = include_bytes!("../../../assets/jettsr_icon_32.png");
const ICON_32_REC_PNG: &[u8] = include_bytes!("../../../assets/jettsr_icon_32_rec.png");

pub struct DecodedRgba {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

fn decode_png_rgba(bytes: &[u8]) -> Result<DecodedRgba> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().context("png header decode failed")?;
    let mut buf = vec![0u8; reader.output_buffer_size().unwrap_or(0)];
    let info = reader.next_frame(&mut buf).context("png frame decode failed")?;
    buf.truncate(info.buffer_size());

    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
            for px in buf.chunks_exact(3) {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        other => anyhow::bail!("unexpected icon color type: {other:?}"),
    };

    Ok(DecodedRgba {
        rgba,
        width: info.width,
        height: info.height,
    })
}

pub fn app_icon_64() -> Result<DecodedRgba> {
    decode_png_rgba(ICON_64_PNG)
}

pub fn tray_icon_idle() -> Result<DecodedRgba> {
    decode_png_rgba(ICON_32_IDLE_PNG)
}

pub fn tray_icon_recording() -> Result<DecodedRgba> {
    decode_png_rgba(ICON_32_REC_PNG)
}
