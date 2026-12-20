//! Export: every page, or some of them, as PNG, JPEG, WebP, AVIF, JPEG XL, or
//! PSD files in a folder, as a CBZ of images, or as a PDF. As images, the pages a long strip
//! was cut into go out as that strip again. The menu picks where they go in a
//! dialog, and the agent's `export` tool is told.

use std::{
    collections::HashSet,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, anyhow, ensure};
use fast_image_resize::Resizer;
use fs_err::File;
use image::{
    ColorType, DynamicImage, Rgba, RgbaImage,
    codecs::{
        avif::AvifEncoder,
        jpeg::JpegEncoder,
        png::{CompressionType, FilterType, PngEncoder},
    },
    imageops,
};
use image::{ExtendedColorType, ImageEncoder as _, Pixel as _, RgbImage};
use jxl_codec::{Channels, EncodeOptions, Quality, Samples};
use koharu_agent::{failed, schema};
use koharu_psd::Labels;
use koharu_renderer::Renderer;
use koharu_scene::{Background, PageId, Project, Session};
use krilla::{Document, geom::Size, image::Image, page::PageSettings};
use parking_lot::Mutex;
use rayon::prelude::*;
use rig_core::tool::{Tool, ToolContext, ToolExecutionError};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use specta::Type;
use tauri::{State, Window};
use tauri_runtime_cef::CefRuntime;

use super::{Result, import::PDF_SCALE};
use crate::app::App;

#[derive(Clone, Debug, Serialize, Deserialize, Type)]
#[serde(default)]
pub struct OutputConfig {
    #[serde(deserialize_with = "percent")]
    #[specta(type = u8)]
    jpeg_quality: u8,
    #[serde(deserialize_with = "percent")]
    #[specta(type = u8)]
    scale_percent: u8,
    auto_compress: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            jpeg_quality: 95,
            scale_percent: 100,
            auto_compress: false,
        }
    }
}

impl koharu_config::Section for OutputConfig {
    const NAME: &'static str = "output";
}

fn percent<'de, D: Deserializer<'de>>(input: D) -> std::result::Result<u8, D::Error> {
    let value = u8::deserialize(input)?;
    if (1..=100).contains(&value) {
        Ok(value)
    } else {
        Err(serde::de::Error::custom(
            "expected an integer from 1 to 100",
        ))
    }
}

/// What the pages go out as: a folder of images or of PSDs, a CBZ of
/// images, or a PDF.
#[derive(Clone, Debug, Deserialize, Type, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    Images(ImageFormat),
    /// With the names of the layers the scene names nothing, in the
    /// interface's language.
    Psd(Labels),
    Cbz(ImageFormat),
    Pdf,
    Zip {
        suffix: String,
    },
}

impl ExportFormat {
    /// The extension of the one file the pages go out as, or none when each
    /// is a file of its own in a folder.
    fn extension(&self) -> Option<&'static str> {
        match self {
            Self::Images(_) | Self::Psd(_) => None,
            Self::Cbz(_) => Some("cbz"),
            Self::Pdf => Some("pdf"),
            Self::Zip { .. } => Some("zip"),
        }
    }
}

/// How a flattened page is written: PNG's without loss, the others at a
/// quality from 1 to 100, where JPEG XL's 100 is lossless.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Type, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ImageFormat {
    Png,
    Jpeg {
        #[schemars(range(min = 1, max = 100))]
        quality: u8,
    },
    Webp {
        #[schemars(range(min = 1, max = 100))]
        quality: u8,
    },
    Avif {
        #[schemars(range(min = 1, max = 100))]
        quality: u8,
    },
    Jxl {
        #[schemars(range(min = 1, max = 100))]
        quality: u8,
    },
}

impl ImageFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg { .. } => "jpg",
            Self::Webp { .. } => "webp",
            Self::Avif { .. } => "avif",
            Self::Jxl { .. } => "jxl",
        }
    }

    /// Fails for an image larger than the format holds or than its readers
    /// open: JPEG's sides are 16 bits; libwebp's `WEBP_MAX_DIMENSION` is
    /// 16383; libavif opens 32768 pixels a side and 16384² in all by
    /// default, as browsers and viewers do; and JPEG XL's codestream level
    /// 5, which every decoder reads, holds 2¹⁸ a side and 2²⁸ in all.
    fn check(self, width: u32, height: u32) -> anyhow::Result<()> {
        let (name, largest, most) = match self {
            Self::Png => return Ok(()),
            Self::Jpeg { .. } => ("JPEG", 65_535, u64::MAX),
            Self::Webp { .. } => ("WebP", 16_383, u64::MAX),
            Self::Avif { .. } => ("AVIF", 32_768, 16_384 * 16_384),
            Self::Jxl { .. } => ("JPEG XL", 1 << 18, 1 << 28),
        };
        ensure!(
            width.max(height) <= largest,
            "a {name} image is at most {largest} pixels a side, and this one is {width}×{height}"
        );
        ensure!(
            u64::from(width) * u64::from(height) <= most,
            "a {name} image holds at most {most} pixels, and this one is {width}×{height}"
        );
        Ok(())
    }

    fn encode(self, image: RgbaImage) -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        match self {
            // The png crate's own default compression: image's, the fastest,
            // leaves a page in near-grays twice the size.
            Self::Png => {
                let encoder = PngEncoder::new_with_quality(
                    &mut bytes,
                    CompressionType::Default,
                    FilterType::Adaptive,
                );
                if image.pixels().all(|pixel| pixel[3] == u8::MAX) {
                    opaque(image).write_with_encoder(encoder)?
                } else {
                    image.write_with_encoder(encoder)?
                }
            }
            // A page with no transparency needs no white under it.
            Self::Jpeg { quality } if image.pixels().all(|pixel| pixel[3] == u8::MAX) => {
                opaque(image)
                    .write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, quality))?
            }
            // JPEG has no transparency, so the page is drawn over white, as
            // Photoshop's JPEG export does. Overlay's rounding can leave that
            // white's alpha at 254.
            Self::Jpeg { quality } => {
                let mut white =
                    RgbaImage::from_pixel(image.width(), image.height(), Rgba([255; 4]));
                imageops::overlay(&mut white, &image, 0, 0);
                opaque(white)
                    .write_with_encoder(JpegEncoder::new_with_quality(&mut bytes, quality))?
            }
            // libwebp leaves out the alpha of a page with no transparency.
            Self::Webp { quality } => {
                let (width, height) = image.dimensions();
                bytes = webp::Encoder::from_rgba(image.as_raw(), width, height)
                    .encode_simple(false, quality.into())
                    .map_err(|error| anyhow!("libwebp failed with {error:?}"))?
                    .to_vec();
            }
            // rav1e's speed 4 of 1 (slowest, smallest) to 10, cavif's default.
            Self::Avif { quality } => {
                let encoder = AvifEncoder::new_with_speed_quality(&mut bytes, 4, quality);
                if image.pixels().all(|pixel| pixel[3] == u8::MAX) {
                    opaque(image).write_with_encoder(encoder)?
                } else {
                    image.write_with_encoder(encoder)?
                }
            }
            Self::Jxl { quality } => {
                let (width, height) = image.dimensions();
                let image = if image.pixels().all(|pixel| pixel[3] == u8::MAX) {
                    opaque(image)
                } else {
                    DynamicImage::ImageRgba8(image)
                };
                let channels = match image.color() {
                    ColorType::L8 => Channels::Gray,
                    ColorType::Rgb8 => Channels::Rgb,
                    _ => Channels::Rgba,
                };
                // 100 is lossless, as `cjxl -q 100` is; libjxl's distance 0
                // still goes through XYB.
                let quality = match quality {
                    100 => Quality::Lossless,
                    q => Quality::Distance(jxl_codec::distance_from_quality(f32::from(q))),
                };
                bytes = jxl_codec::encode(
                    &jxl_codec::Image::new(width, height, channels, Samples::U8(image.as_bytes())),
                    &EncodeOptions {
                        quality,
                        ..EncodeOptions::default()
                    },
                )?;
            }
        }
        Ok(bytes)
    }
}

/// An opaque `image`, its alpha dropped unread, in the fewest channels that
/// hold it exactly: gray when every pixel is a gray, RGB otherwise.
fn opaque(image: RgbaImage) -> DynamicImage {
    let gray = image.pixels().all(|Rgba([r, g, b, _])| r == g && g == b);
    let image = DynamicImage::ImageRgba8(image);
    if gray {
        DynamicImage::ImageLuma8(image.to_luma8())
    } else {
        DynamicImage::ImageRgb8(image.to_rgb8())
    }
}

/// Picks where the open project's pages go, and writes them there: `pages`
/// alone, or every page when it's `None`, in the project's order. A picked
/// folder already holding files of the kind the export writes is answered,
/// with nothing written, as Lightroom's export asks before replacing one;
/// given back as `destination`, the export writes into it.
#[tauri::command]
#[specta::specta]
pub async fn export(
    app: State<'_, Arc<App>>,
    window: Window<CefRuntime>,
    pages: Option<Vec<PageId>>,
    format: ExportFormat,
    destination: Option<PathBuf>,
) -> Result<Option<PathBuf>> {
    let name = app
        .project
        .lock()
        .as_ref()
        .map(|project| project.name.clone())
        .context("no project is open")?;
    let dialog = rfd::AsyncFileDialog::new().set_parent(&window);
    // Given back once the user agreed to export into it.
    let agreed = destination.is_some();
    let picked = match format.extension() {
        _ if agreed => None,
        None => dialog.pick_folder().await,
        Some(e) => {
            // Both cases on Linux, as import's Pages filter.
            let pattern = match cfg!(target_os = "linux") {
                true => String::from_iter(e.chars().map(|c| format!("[{c}{}]", c.to_uppercase()))),
                false => e.to_owned(),
            };
            dialog
                .set_file_name(match &format {
                    ExportFormat::Zip { suffix } => format!("{name} [{suffix}].zip"),
                    _ => format!("{name}.{e}"),
                })
                .add_filter(e.to_uppercase(), &[pattern])
                .save_file()
                .await
        }
    };
    let Some(destination) = destination.or(picked.map(|picked| picked.path().to_owned())) else {
        return Ok(None);
    };
    // A folder already holding files of the kind the export writes is asked
    // about first.
    let kind = match &format {
        ExportFormat::Images(format) => Some(format.extension()),
        ExportFormat::Psd(_) => Some("psd"),
        ExportFormat::Cbz(_) | ExportFormat::Pdf | ExportFormat::Zip { .. } => None,
    };
    if let Some(kind) = kind
        && !agreed
        && fs_err::read_dir(&destination)?.flatten().any(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|its| its.eq_ignore_ascii_case(kind))
        })
    {
        return Ok(Some(destination));
    }
    // What's being typed is exported too.
    app.screen.finish_typing(Arc::clone(&app)).await;
    let app = Arc::clone(&app);
    tokio::task::spawn_blocking(move || {
        let session = app.session()?;
        write(
            &session,
            &app.renderer,
            pages.as_deref(),
            format,
            &destination,
            &koharu_config::get()?,
        )
    })
    .await??;
    Ok(None)
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExportArgs {
    /// Where the pages go on this machine, as an absolute path: the folder
    /// images or PSDs are written into, made if it isn't there, or the
    /// `.cbz` or `.pdf` file itself.
    destination: PathBuf,
    /// The pages to export, which go out in the project's order whatever
    /// theirs; every page when left out.
    pages: Option<Vec<PageId>>,
    /// What the pages go out as.
    format: ExportFormat,
}

/// The agent's `export`: the menu's, to where it's told.
pub(crate) struct Export;

impl Tool for Export {
    const NAME: &'static str = "export";
    type Args = ExportArgs;
    type Output = Vec<String>;
    type Error = ToolExecutionError;

    fn description(&self) -> String {
        "Write the project's pages, or some of them, to files on this machine as the editor's \
         export does: PNG, JPEG, WebP, AVIF, JPEG XL, or layered PSD files in a folder, each \
         named after the file its page came from, or by its number in the project when none \
         did, or one CBZ or PDF. Replaces the files already there. Answers the names of the files \
         written."
            .to_owned()
    }

    fn parameters(&self) -> Value {
        schema::<ExportArgs>()
    }

    async fn call(
        &self,
        context: &mut ToolContext,
        args: ExportArgs,
    ) -> std::result::Result<Vec<String>, Self::Error> {
        let tools = koharu_agent::project(context)?;
        let ExportArgs {
            destination,
            pages,
            format,
        } = args;
        // On a blocking thread, an export already writing finishes even when
        // the call is dropped.
        tokio::task::spawn_blocking(move || {
            if !destination.is_absolute() {
                return Err(failed("the destination isn't an absolute path"));
            }
            // So a model's CBZ or PDF replaces no file of another kind.
            if let Some(extension) = format.extension()
                && !destination
                    .extension()
                    .is_some_and(|its| its.eq_ignore_ascii_case(extension))
            {
                return Err(failed(format!("the destination isn't a .{extension} file")));
            }
            let all = || tools.session().lock().project().pages().count();
            if pages.as_ref().map_or_else(all, Vec::len) == 0 {
                return Err(failed("there are no pages to export"));
            }
            write(
                tools.session(),
                tools.renderer(),
                pages.as_deref(),
                format,
                &destination,
                &koharu_config::get().map_err(failed)?,
            )
            .map_err(|error| failed(format!("{error:#}")))
        })
        .await
        .map_err(failed)?
    }
}

/// Held by the export that's writing. Another is refused, not kept waiting,
/// so two never write the same file, and none starts after its caller left.
static EXPORTING: Mutex<()> = Mutex::new(());

/// Writes the project's pages to `destination`, a folder for images and PSDs,
/// made if it isn't there, or the file itself for a CBZ or a PDF: `pages`
/// alone, or every page when it's `None`, in the project's order. A page the
/// project doesn't have fails it before anything is written, and so does
/// another export still writing. Answers the names of the files written.
fn write(
    session: &Mutex<Session>,
    renderer: &Renderer,
    pages: Option<&[PageId]>,
    format: ExportFormat,
    destination: &Path,
    output: &OutputConfig,
) -> anyhow::Result<Vec<String>> {
    let project = session.lock().project();
    for page in pages.into_iter().flatten() {
        project.page(*page)?;
    }
    let order: Vec<PageId> = project.pages().map(|page| page.id).collect();
    let _exporting = EXPORTING
        .try_lock()
        .context("another export is still writing")?;
    let digits = order.len().to_string().len().max(3);
    // A page keeps its number in the project whichever pages go with it, so
    // one exported again replaces its own file.
    let pages = order
        .iter()
        .enumerate()
        .filter(|(_, page)| pages.is_none_or(|pages| pages.contains(page)))
        .map(|(index, &page)| (format!("{:0digits$}", index + 1), page));
    let passing = renderer.passing();
    let draw = |page| -> anyhow::Result<RgbaImage> {
        let frame = passing.render(&session.lock(), page)?;
        Ok(frame.rasterize()?.image)
    };
    let join = |run: &Run| -> anyhow::Result<RgbaImage> {
        if let [page] = run.pages[..] {
            return draw(page);
        }
        let mut strip = RgbaImage::new(run.width, run.height);
        let mut top = 0;
        for &page in &run.pages {
            let image = draw(page)?;
            imageops::replace(&mut strip, &image, 0, top);
            top += i64::from(image.height());
        }
        Ok(strip)
    };
    if format.extension().is_none() {
        fs_err::create_dir_all(destination)?;
    }
    let mut written = Vec::new();
    // The files before a page that fails stay in the folder, so the failure
    // names them.
    let mut file = |name: String, bytes: anyhow::Result<Vec<u8>>| {
        bytes
            .and_then(|bytes| Ok(fs_err::write(destination.join(&name), bytes)?))
            .with_context(|| format!("wrote {written:?}, then failed on {name}"))?;
        written.push(name);
        anyhow::Ok(())
    };
    let encode = |image, format: ImageFormat| {
        let image = output.scale(image)?;
        if format == ImageFormat::Png && output.auto_compress {
            let mut bytes = Vec::new();
            output.png(&image, &mut bytes)?;
            Ok(bytes)
        } else {
            format.encode(image)
        }
    };
    match format {
        ExportFormat::Zip { .. } => {
            let file = tempfile::NamedTempFile::new_in(
                destination.parent().context("missing archive directory")?,
            )?;
            let mut archive = ::zip::ZipWriter::new(std::io::BufWriter::new(file));
            for (number, page) in pages {
                archive.start_file(
                    format!("{number}.jpg"),
                    ::zip::write::SimpleFileOptions::default()
                        .compression_method(::zip::CompressionMethod::Stored),
                )?;
                output.jpeg(&output.scale(draw(page)?)?, &mut archive)?;
            }
            archive.finish()?.into_inner()?.persist(destination)?;
            written.extend(file_name(destination));
        }
        // Drawing takes the session, so runs are drawn in order, a batch at a
        // time, and each batch is encoded across rayon, as PDF import renders
        // its pages.
        ExportFormat::Images(format) => {
            let runs = runs(&project, pages, format)?;
            let mut taken = HashSet::new();
            for batch in runs.chunks(rayon::current_num_threads()) {
                let drawn: Vec<_> = batch.iter().map(&join).collect();
                let encoded: Vec<_> = (drawn.into_par_iter())
                    .map(|image| image.and_then(|image| encode(image, format)))
                    .collect();
                for (run, image) in batch.iter().zip(encoded) {
                    let name = project.page(run.pages[0])?.name.as_deref();
                    file(
                        page_file(&run.number, name, format.extension(), &mut taken),
                        image,
                    )?;
                }
            }
        }
        ExportFormat::Psd(labels) => {
            let mut taken = HashSet::new();
            for (number, page) in pages {
                let name = project.page(page)?.name.as_deref();
                let psd = koharu_psd::export(&session.lock(), renderer, page, &labels);
                file(
                    page_file(&number, name, "psd", &mut taken),
                    psd.map_err(Into::into),
                )?;
            }
        }
        ExportFormat::Cbz(format) => {
            let runs = runs(&project, pages, format)?;
            let mut archive = ::zip::ZipWriter::new(File::create(destination)?);
            // Already-compressed images gain nothing from deflate.
            let options = ::zip::write::SimpleFileOptions::default()
                .compression_method(::zip::CompressionMethod::Stored);
            for batch in runs.chunks(rayon::current_num_threads()) {
                let drawn: Vec<_> = batch.iter().map(&join).collect();
                let encoded: Vec<_> = (drawn.into_par_iter())
                    .map(|image| image.and_then(|image| encode(image, format)))
                    .collect();
                for (run, image) in batch.iter().zip(encoded) {
                    archive
                        .start_file(format!("{}.{}", run.number, format.extension()), options)?;
                    archive.write_all(&image?)?;
                }
            }
            archive.finish()?;
            written.extend(file_name(destination));
        }
        ExportFormat::Pdf => {
            let mut document = Document::new();
            for (_, page) in pages {
                let image = draw(page)?;
                let (width, height) = image.dimensions();
                // Import's own scale, so a page read back keeps its pixels.
                let size = Size::from_wh(width as f32 / PDF_SCALE, height as f32 / PDF_SCALE)
                    .context("a page has no pixels")?;
                document
                    .start_page_with(PageSettings::new(size))
                    .surface()
                    .draw_image(Image::from_rgba8(image.into_raw(), width, height), size);
            }
            fs_err::write(destination, document.finish()?)?;
            written.extend(file_name(destination));
        }
    }
    Ok(written)
}

/// Pages that go out as one image: a page, or a run of the pages a long strip
/// was cut into, each showing the part of it right under the last's, joined
/// as Clip Studio Paint's Export webtoon writes a long canvas whole. It takes
/// its first page's number, so exporting it again replaces its own file.
struct Run {
    number: String,
    pages: Vec<PageId>,
    width: u32,
    height: u32,
}

/// `pages`, numbered, as the images they go out as in `format`; fails before
/// any is drawn when one is larger than it holds.
fn runs(
    project: &Project,
    pages: impl IntoIterator<Item = (String, PageId)>,
    format: ImageFormat,
) -> anyhow::Result<Vec<Run>> {
    let mut runs: Vec<Run> = Vec::new();
    let mut last = None;
    for (number, id) in pages {
        let page = project.page(id)?;
        match runs.last_mut() {
            Some(run) if continues(last, page.background) => {
                run.pages.push(id);
                run.height += page.size.height;
            }
            _ => runs.push(Run {
                number,
                pages: vec![id],
                width: page.size.width,
                height: page.size.height,
            }),
        }
        last = page.background;
    }
    for run in &runs {
        format.check(run.width, run.height)?;
    }
    Ok(runs)
}

/// Whether a page with background `next` shows the part of a strip right
/// under one with `previous`.
fn continues(previous: Option<Background>, next: Option<Background>) -> bool {
    let (Some(previous), Some(next)) = (previous, next) else {
        return false;
    };
    let (Some(above), Some(below)) = (previous.region, next.region) else {
        return false;
    };
    previous.file == next.file
        && above.x == below.x
        && above.width == below.width
        && i64::from(above.y) + i64::from(above.height) == i64::from(below.y)
}

/// The name of the file at `path`.
fn file_name(path: &Path) -> Option<String> {
    Some(path.file_name()?.to_string_lossy().into_owned())
}

/// A page's file in a folder, as Lightroom and Photoshop's Image Processor
/// keep a photo's file name: the page's `name`, cleared of what a file name
/// can't hold, or its `number` when it has none, with `-1`, `-2`… on one an
/// earlier file of the export, in `taken`, took.
fn page_file(
    number: &str,
    name: Option<&str>,
    extension: &str,
    taken: &mut HashSet<String>,
) -> String {
    let name = name.map(sanitize_filename::sanitize);
    let mut stem = name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| number.to_owned());
    // A name holds 255 bytes on Linux and macOS, and 255 UTF-16 units on
    // Windows, which never outnumber its bytes; this leaves room for the
    // suffix and the extension.
    stem.truncate(stem.floor_char_boundary(255 - 8 - extension.len()));
    let mut file = format!("{stem}.{extension}");
    let mut copy = 0;
    // Lowercased, as Windows and macOS compare names.
    while !taken.insert(file.to_lowercase()) {
        copy += 1;
        file = format!("{stem}-{copy}.{extension}");
    }
    file
}

impl OutputConfig {
    fn scale(&self, image: RgbaImage) -> anyhow::Result<RgbaImage> {
        if self.scale_percent == 100 {
            return Ok(image);
        }
        let scaled = |n| ((u64::from(n) * u64::from(self.scale_percent) + 50) / 100).max(1) as u32;
        let mut result = RgbaImage::new(scaled(image.width()), scaled(image.height()));
        Resizer::new().resize(&image, &mut result, None)?;
        Ok(result)
    }

    fn png(&self, image: &RgbaImage, writer: impl Write) -> image::ImageResult<()> {
        let compression = if self.auto_compress {
            CompressionType::Best
        } else {
            CompressionType::default()
        };
        PngEncoder::new_with_quality(writer, compression, Default::default()).write_image(
            image,
            image.width(),
            image.height(),
            ExtendedColorType::Rgba8,
        )
    }

    fn jpeg(&self, image: &RgbaImage, mut writer: impl Write) -> anyhow::Result<()> {
        let rgb = RgbImage::from_fn(image.width(), image.height(), |x, y| {
            let mut paper = Rgba([255; 4]);
            paper.blend(image.get_pixel(x, y));
            paper.to_rgb()
        });
        if !self.auto_compress {
            JpegEncoder::new_with_quality(writer, self.jpeg_quality).encode_image(&rgb)?;
            return Ok(());
        }
        // A soft per-page target: keep the selected resolution, and limit the
        // quality reduction so that fine text survives on very dense pages.
        let mut quality = self.jpeg_quality;
        let floor = quality.min(60);
        let mut smallest = Vec::new();
        loop {
            let mut candidate = Vec::new();
            JpegEncoder::new_with_quality(&mut candidate, quality).encode_image(&rgb)?;
            if smallest.is_empty() || candidate.len() < smallest.len() {
                smallest = candidate;
            }
            if smallest.len() <= 1024 * 1024 || quality == floor {
                break;
            }
            quality = quality.saturating_sub(5).max(floor);
        }
        writer.write_all(&smallest)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;
    use std::io::Read as _;

    #[test]
    fn jpeg_zip_numbers_rendered_pages_in_project_order_on_white() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut session = Session::create(dir.path().join("book.khr"), Default::default())?;
        session.apply(serde_json::from_value(serde_json::json!({
            "label": "pages",
            "ops": [
                {"op":"add_page","id":"$ink","index":0,"size":{"width":64,"height":32}},
                {"op":"add_layer","page":"$ink","index":0,"layer":{"kind":"shape",
                 "path":"M0 0 H32 V32 H0 Z","fill":[0.0,0.0,0.0,0.5]}},
                {"op":"add_page","id":"$blank","index":0,"size":{"width":48,"height":24}}
            ]
        }))?)?;
        let destination = dir.path().join("test.zip");
        let session = Mutex::new(session);
        let renderer = Renderer::new();
        let labels = Labels {
            background: "Background".into(),
            cleanup: "Cleanup".into(),
            outline: "Outline".into(),
        };
        let export = |format, dest: &Path, output: &OutputConfig| {
            write(&session, &renderer, None, format, dest, output)
        };
        let zip = || ExportFormat::Zip {
            suffix: "koharu机翻".into(),
        };
        export(zip(), &destination, &OutputConfig::default())?;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(destination)?)?;
        assert_eq!(archive.len(), 2);
        for (i, size) in [(48, 24), (64, 32)].into_iter().enumerate() {
            let mut member = archive.by_index(i)?;
            assert_eq!(member.name()?, format!("{:03}.jpg", i + 1));
            let mut bytes = Vec::new();
            member.read_to_end(&mut bytes)?;
            assert_eq!(image::guess_format(&bytes)?, ImageFormat::Jpeg);
            let rgb = image::load_from_memory(&bytes)?.into_rgb8();
            assert_eq!(rgb.dimensions(), size);
            assert_eq!(rgb.get_pixel(40, 12).0, [255; 3]);
            if i == 1 {
                assert!(
                    rgb.get_pixel(16, 16)
                        .0
                        .iter()
                        .all(|v| (124..=131).contains(v))
                );
            }
        }
        let selected_zip = dir.path().join("selected.zip");
        let selected = session.lock().project().pages().nth(1).unwrap().id;
        write(
            &session,
            &renderer,
            Some(&[selected]),
            zip(),
            &selected_zip,
            &OutputConfig::default(),
        )?;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(selected_zip)?)?;
        assert_eq!(archive.len(), 1);
        assert_eq!(archive.by_index(0)?.name()?, "002.jpg");

        let output = OutputConfig {
            scale_percent: 50,
            jpeg_quality: 72,
            auto_compress: true,
        };
        export(
            ExportFormat::Images(super::ImageFormat::Png),
            dir.path(),
            &output,
        )?;
        let png = fs_err::read(dir.path().join("002.png"))?;
        let scaled = image::load_from_memory(&png)?.into_rgba8();
        assert_eq!(scaled.dimensions(), (32, 16));
        assert_eq!(scaled.get_pixel(25, 8)[3], 0);
        let cbz = dir.path().join("scaled.cbz");
        export(ExportFormat::Cbz(super::ImageFormat::Png), &cbz, &output)?;
        let mut comics = zip::ZipArchive::new(std::fs::File::open(cbz)?)?;
        let mut bytes = Vec::new();
        comics.by_name("002.png")?.read_to_end(&mut bytes)?;
        assert_eq!(bytes, png);

        let resized_zip = dir.path().join("scaled.zip");
        export(zip(), &resized_zip, &output)?;
        let mut jpeg_archive = zip::ZipArchive::new(std::fs::File::open(resized_zip)?)?;
        bytes.clear();
        jpeg_archive.by_name("002.jpg")?.read_to_end(&mut bytes)?;
        let mut expected = Vec::new();
        OutputConfig {
            auto_compress: false,
            ..output.clone()
        }
        .jpeg(&scaled, &mut expected)?;
        assert_eq!(bytes, expected);
        let mut original_quality = Vec::new();
        OutputConfig::default().jpeg(&scaled, &mut original_quality)?;
        assert_ne!(expected, original_quality);

        export(ExportFormat::Psd(labels), dir.path(), &output)?;
        let psd = fs_err::read(dir.path().join("002.psd"))?;
        assert_eq!(u32::from_be_bytes(psd[14..18].try_into()?), 32);
        assert_eq!(u32::from_be_bytes(psd[18..22].try_into()?), 64);
        Ok(())
    }
    #[test]
    fn auto_compression_reduces_an_oversized_jpeg_at_the_selected_resolution() -> anyhow::Result<()>
    {
        let mut random = 1_u32;
        let page = RgbaImage::from_fn(1024, 1024, |_, _| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            let [r, g, b, _] = random.to_le_bytes();
            Rgba([r, g, b, 255])
        });
        let mut manual = Vec::new();
        let mut auto = Vec::new();
        OutputConfig::default().jpeg(&page, &mut manual)?;
        OutputConfig {
            auto_compress: true,
            ..Default::default()
        }
        .jpeg(&page, &mut auto)?;
        assert!(manual.len() > 1024 * 1024);
        assert!(auto.len() <= 1024 * 1024);
        assert_eq!(
            image::load_from_memory(&auto)?.into_rgb8().dimensions(),
            page.dimensions()
        );
        Ok(())
    }
}
