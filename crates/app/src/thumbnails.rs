//! Small pictures of image files. They are kept in a cache folder, so that each file is only
//! fetched once.

use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    io::{Cursor, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
    time::SystemTime,
};

use anyhow::{Context, Result, ensure};
use drive_core::{Entry, Provider, profile::write_atomic};
use gpui::{DevicePixels, RenderImage, SvgRenderer, SvgSize, size};
use image::{DynamicImage, Frame, ImageDecoder, ImageReader, Limits, RgbaImage};
use tokio::io::AsyncReadExt;

use crate::sort::extension;

/// How large a picture is drawn. It has twice the pixels, for sharp screens.
pub const WIDTH: f32 = 96.;
pub const HEIGHT: f32 = 64.;
const PIXELS: (u32, u32) = (WIDTH as u32 * 2, HEIGHT as u32 * 2);
/// Larger files are not fetched for a picture. Files of this computer cost no traffic.
const LARGEST: u64 = 10_000_000;
const LARGEST_LOCAL: u64 = 50_000_000;
/// The cache is cut to this size when the app starts.
const CACHE: u64 = 200_000_000;

fn largest(local: bool) -> u64 {
    if local { LARGEST_LOCAL } else { LARGEST }
}

/// What the picture of a file is kept under; a changed file gets another one. Empty for files
/// that have none.
pub fn key(e: &Entry, local: bool) -> Option<u64> {
    let known = matches!(
        extension(e).as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "tif" | "tiff" | "ico" | "svg"
    );
    if !known || e.size.is_some_and(|size| size > largest(local)) {
        return None;
    }
    let mut hasher = DefaultHasher::new();
    (&e.id, e.size, e.modified).hash(&mut hasher);
    Some(hasher.finish())
}

/// The picture from the cache, or else from the provider. `source` is the connection.
pub async fn load(
    source: String,
    key: u64,
    provider: Arc<dyn Provider>,
    file: Entry,
    svg: SvgRenderer,
) -> Result<Arc<RenderImage>> {
    let cached = folder()?.join(source).join(format!("{key:016x}.png"));
    let path = cached.clone();
    let found = tokio::task::spawn_blocking(move || {
        let picture = image::load_from_memory(&fs::read(&path).ok()?).ok()?;
        // The ones used last are kept longest.
        let file = fs::File::options().write(true).open(&path);
        let _ = file.and_then(|f| f.set_modified(SystemTime::now()));
        Some(picture.into_rgba8())
    });
    if let Some(picture) = found.await? {
        return Ok(to_render(picture));
    }
    let data = match provider.thumbnail(&file).await? {
        Some(small) => small,
        None => provider.read(&file).await?,
    };
    // Not every server tells the size before.
    let mut bytes = Vec::new();
    let largest = largest(provider.local_path(&file).is_some());
    data.take(largest + 1).read_to_end(&mut bytes).await?;
    ensure!(bytes.len() as u64 <= largest, "too large");
    tokio::task::spawn_blocking(move || {
        let picture = decode(&bytes, &svg)?;
        let mut png = Vec::new();
        picture.write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)?;
        // Without the cache it is fetched again next time, that is all.
        let _ = private_folder(&cached).and_then(|()| write_atomic(&cached, &png));
        Ok(to_render(picture))
    })
    .await?
}

fn decode(bytes: &[u8], svg: &SvgRenderer) -> Result<RgbaImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let picture = if reader.format().is_some() {
        // A small file can claim to be a huge picture.
        let mut limits = Limits::default();
        limits.max_alloc = Some(256 << 20);
        reader.limits(limits);
        let mut decoder = reader.into_decoder()?;
        let orientation = decoder.orientation()?;
        let mut picture = DynamicImage::from_decoder(decoder)?;
        picture.apply_orientation(orientation);
        picture
    } else {
        ensure!(!bytes.starts_with(&[0x1f, 0x8b]), "a compressed SVG");
        let width = size(DevicePixels(PIXELS.0 as i32), DevicePixels(0));
        let drawn = svg.render_parsed(&svg.parse_svg(bytes)?, SvgSize::Size(width))?;
        let size = drawn.size(0);
        let mut pixels = drawn.as_bytes(0).context("an empty SVG")?.to_vec();
        swap(&mut pixels);
        RgbaImage::from_raw(size.width.0 as u32, size.height.0 as u32, pixels)
            .context("an empty SVG")?
            .into()
    };
    let small = picture.width() <= PIXELS.0 && picture.height() <= PIXELS.1;
    Ok(if small {
        picture
    } else {
        picture.thumbnail(PIXELS.0, PIXELS.1)
    }
    .into_rgba8())
}

/// GPUI wants blue first.
fn swap(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

fn to_render(mut picture: RgbaImage) -> Arc<RenderImage> {
    swap(&mut picture);
    Arc::new(RenderImage::new(vec![Frame::new(picture)]))
}

fn folder() -> Result<PathBuf> {
    let cache = dirs::cache_dir().context("This system has no cache folder")?;
    Ok(cache.join("com.iagapie.drive").join("thumbnails"))
}

/// Creates the folder of a file so that only the user can look into it.
fn private_folder(file: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    Ok(builder.create(file.parent().context("bad path")?)?)
}

/// Deletes the pictures of a connection.
pub fn forget(source: &str) -> Result<()> {
    match fs::remove_dir_all(folder()?.join(source)) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// Makes room when the cache got too large.
pub fn clean() {
    if let Ok(folder) = folder() {
        shrink(&folder, CACHE);
    }
}

/// Deletes the files that were not used for the longest time, until the rest fits.
fn shrink(folder: &Path, most: u64) {
    let sources = folder.read_dir().into_iter().flatten().flatten();
    let files = sources.flat_map(|s| s.path().read_dir().into_iter().flatten().flatten());
    let mut files: Vec<_> = files
        .filter_map(|f| {
            let about = f.metadata().ok()?;
            Some((about.modified().ok()?, about.len(), f.path()))
        })
        .collect();
    files.sort();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    for (_, size, path) in files {
        if total <= most {
            break;
        }
        if fs::remove_file(path).is_ok() {
            total -= size;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use drive_core::Kind;

    use super::*;

    #[test]
    fn makes_small_pictures() {
        let svg = SvgRenderer::new(Arc::new(()));
        let png = |width, height| {
            let mut out = Vec::new();
            RgbaImage::from_pixel(width, height, image::Rgba([200, 100, 0, 255]))
                .write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
                .unwrap();
            out
        };
        let large = decode(&png(1000, 1000), &svg).unwrap();
        assert_eq!(large.dimensions(), (128, 128));
        assert_eq!(large.get_pixel(5, 5).0, [200, 100, 0, 255]);
        let small = decode(&png(16, 16), &svg).unwrap();
        assert_eq!(small.dimensions(), (16, 16), "not made larger");
        let drawing = br##"<svg xmlns="http://www.w3.org/2000/svg" width="10" height="1000">
            <rect width="10" height="1000" fill="#c86400"/></svg>"##;
        let drawing = decode(drawing, &svg).unwrap();
        assert_eq!(drawing.height(), 128);
        assert_eq!(drawing.get_pixel(0, 60).0, [200, 100, 0, 255]);
        assert!(decode(b"not a picture", &svg).is_err());
    }

    #[test]
    fn knows_changed_files_and_large_ones() {
        let mut e = Entry::new("/a.JPG", "a.JPG", Kind::File);
        let first = key(&e, false);
        assert!(first.is_some());
        e.modified = Some(1);
        assert_ne!(key(&e, false), first);
        e.size = Some(LARGEST + 1);
        assert_eq!(key(&e, false), None);
        assert!(key(&e, true).is_some());
        assert_eq!(key(&Entry::new("/a.txt", "a.txt", Kind::File), true), None);
    }

    #[test]
    fn deletes_the_oldest_first() {
        let dir = tempfile::tempdir().unwrap();
        for (name, age) in [("one/old", 30), ("two/older", 60), ("two/new", 0)] {
            let path = dir.path().join(name);
            private_folder(&path).unwrap();
            fs::write(&path, [0; 10]).unwrap();
            let file = fs::File::options().write(true).open(&path).unwrap();
            let then = SystemTime::now() - Duration::from_secs(age);
            file.set_modified(then).unwrap();
        }
        shrink(dir.path(), 20);
        assert!(!dir.path().join("two/older").exists());
        assert!(dir.path().join("one/old").exists());
        shrink(dir.path(), 10);
        assert!(!dir.path().join("one/old").exists());
        assert!(dir.path().join("two/new").exists());
    }
}
