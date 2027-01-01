use super::MediaFormat;

pub(super) fn is_animated(bytes: &[u8], kind: MediaFormat) -> bool {
    match kind {
        MediaFormat::Gif => gif_has_multiple_frames(bytes),
        MediaFormat::Png => png_has_animation_control_chunk(bytes),
        MediaFormat::WebP => webp_has_animation(bytes),
        MediaFormat::Jpeg => false,
    }
}

fn gif_has_multiple_frames(bytes: &[u8]) -> bool {
    if bytes.len() < 13 || !bytes.starts_with(b"GIF8") {
        return false;
    }
    let packed = bytes[10];
    let global_color_table_len = if packed & 0x80 != 0 {
        3usize.saturating_mul(1usize << ((packed & 0x07) + 1))
    } else {
        0
    };
    let mut index = 13usize.saturating_add(global_color_table_len);
    let mut frames = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            0x2C => {
                frames += 1;
                if frames > 1 {
                    return true;
                }
                if index + 10 > bytes.len() {
                    return false;
                }
                let packed = bytes[index + 9];
                index += 10;
                if packed & 0x80 != 0 {
                    index = index
                        .saturating_add(3usize.saturating_mul(1usize << ((packed & 0x07) + 1)));
                }
                if index >= bytes.len() {
                    return false;
                }
                index += 1; // GIF compression code size.
                index = skip_gif_sub_blocks(bytes, index);
            }
            0x21 => {
                if index + 2 > bytes.len() {
                    return false;
                }
                index = skip_gif_sub_blocks(bytes, index + 2);
            }
            0x3B => return false,
            _ => return false,
        }
    }
    false
}

fn skip_gif_sub_blocks(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        let len = bytes[index] as usize;
        index += 1;
        if len == 0 {
            break;
        }
        index = index.saturating_add(len);
    }
    index
}

fn png_has_animation_control_chunk(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return false;
    }
    let mut index = 8usize;
    while index + 12 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[index],
            bytes[index + 1],
            bytes[index + 2],
            bytes[index + 3],
        ]) as usize;
        let chunk_type = &bytes[index + 4..index + 8];
        if chunk_type == b"acTL" {
            return true;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            return false;
        }
        index = index.saturating_add(12).saturating_add(length);
    }
    false
}

fn webp_has_animation(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut index = 12usize;
    while index + 8 <= bytes.len() {
        let chunk_type = &bytes[index..index + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[index + 4],
            bytes[index + 5],
            bytes[index + 6],
            bytes[index + 7],
        ]) as usize;
        let payload_start = index + 8;
        if chunk_type == b"VP8X" && payload_start < bytes.len() && bytes[payload_start] & 0x02 != 0
        {
            return true;
        }
        if chunk_type == b"ANIM" || chunk_type == b"ANMF" {
            return true;
        }
        index = payload_start
            .saturating_add(chunk_len)
            .saturating_add(chunk_len % 2);
    }
    false
}
