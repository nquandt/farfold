//! Small pictures for the page. A folder with large photos must not come from the server for this:
//! cameras put a small picture at the start of each photo, and farfold reads only that part.
use crate::proto::Fault;
use crate::vfs::{BLOCK, Vfs};
use image::metadata::Orientation;
use image::{DynamicImage, ImageFormat, ImageReader, Limits};
use std::io::Cursor;

/// The place of the small picture next to the parts of the file.
const PLACE: u64 = 1 << 62;
const EDGE: u32 = 360;
/// Without a small picture inside, a file must be this small, or be on this computer already.
const SMALL: u64 = 1 << 20;
pub const MOST: u64 = 48 << 20;

fn decode(data: &[u8]) -> Option<DynamicImage> {
    let mut r = ImageReader::new(Cursor::new(data)).with_guessed_format().ok()?;
    // A tiny file can say that it is a giant picture.
    let mut l = Limits::default();
    l.max_image_width = Some(20_000);
    l.max_image_height = Some(20_000);
    l.max_alloc = Some(400 << 20);
    r.limits(l);
    r.decode().ok()
}

fn finish(mut i: DynamicImage, turn: Orientation) -> Option<Vec<u8>> {
    i.apply_orientation(turn);
    if i.width() > EDGE || i.height() > EDGE {
        i = i.thumbnail(EDGE, EDGE);
    }
    let mut out = Cursor::new(vec![]);
    // PNG keeps what one can see through.
    if i.color().has_alpha() {
        i.write_to(&mut out, ImageFormat::Png).ok()?;
    } else {
        i.to_rgb8().write_to(&mut out, ImageFormat::Jpeg).ok()?;
    }
    Some(out.into_inner())
}

/// The direction of the photo, and the small picture in it.
fn inside(head: &[u8]) -> (Orientation, Option<Vec<u8>>) {
    let Ok(e) = exif::Reader::new().read_from_container(&mut Cursor::new(head)) else { return (Orientation::NoTransforms, None) };
    let n = |t, i| e.get_field(t, i).and_then(|f| f.value.get_uint(0));
    let turn = n(exif::Tag::Orientation, exif::In::PRIMARY).and_then(|v| Orientation::from_exif(v as u8)).unwrap_or(Orientation::NoTransforms);
    let small = (|| {
        let at = n(exif::Tag::JPEGInterchangeFormat, exif::In::THUMBNAIL)? as usize;
        let len = n(exif::Tag::JPEGInterchangeFormatLength, exif::In::THUMBNAIL)? as usize;
        Some(e.buf().get(at..at.checked_add(len)?)?.to_vec())
    })();
    (turn, small)
}

pub fn is_picture(path: &str) -> bool {
    let end = path.rsplit('.').next().unwrap_or("").to_lowercase();
    ["jpg", "jpeg", "png", "gif", "webp", "bmp"].contains(&end.as_str())
}
/// The small picture of a whole file.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn of(all: &[u8]) -> Option<Vec<u8>> {
    let turn = if all.starts_with(b"\xff\xd8") { inside(all).0 } else { Orientation::NoTransforms };
    finish(decode(all)?, turn)
}

/// None: the page shows a symbol.
pub fn make(v: &Vfs, path: &str) -> Result<Option<Vec<u8>>, Fault> {
    let end = path.rsplit('.').next().unwrap_or("").to_lowercase();
    if !is_picture(path) {
        return Ok(None);
    }
    let a = v.stat(path)?;
    if let Some(t) = v.local().and_then(|l| l.shelf.get(a.version, PLACE)) {
        return Ok(Some(t));
    }
    // The server made one when the photo came.
    if let Ok(t) = v.remote().small(path, a.version)
        && !t.is_empty()
    {
        if let Some(l) = v.local() {
            l.shelf.put(a.version, PLACE, &t);
        }
        return Ok(Some(t));
    }
    let h = v.open(path)?;
    let mut turn = Orientation::NoTransforms;
    let mut out = None;
    if end.starts_with("jp") {
        let (t, small) = inside(&v.read(&h, 0, BLOCK as u32)?);
        turn = t;
        out = small.and_then(|s| finish(decode(&s)?, turn));
    }
    let here = v.local().is_some_and(|l| l.shelf.how_much(a.version, a.size.div_ceil(BLOCK)) == 2);
    if out.is_none() && (a.size <= SMALL || here && a.size <= MOST) {
        let mut all = Vec::with_capacity(a.size as usize);
        while (all.len() as u64) < a.size {
            let d = v.read(&h, all.len() as u64, 1 << 20)?;
            if d.is_empty() {
                break;
            }
            all.extend(d);
        }
        out = decode(&all).and_then(|i| finish(i, turn));
    }
    if let (Some(l), Some(t)) = (v.local(), &out) {
        l.shelf.put(a.version, PLACE, t);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_get_small_and_bad_ones_do_no_harm() {
        let mut b = Cursor::new(vec![]);
        DynamicImage::new_rgb8(1200, 600).write_to(&mut b, ImageFormat::Jpeg).unwrap();
        let t = finish(decode(b.get_ref()).unwrap(), Orientation::Rotate90).unwrap();
        let t = decode(&t).unwrap();
        assert_eq!((t.width(), t.height()), (180, 360));
        assert!(decode(b"GIF89a\xff\xff\xff\xff\0\0\0").is_none() && decode(b"").is_none());
        assert!(inside(b"\xff\xd8\xff\xe1\xff\xffExif\0\0II*\0\xff\xff\xff\xff").1.is_none());
    }
}
