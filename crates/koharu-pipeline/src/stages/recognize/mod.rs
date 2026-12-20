//! Recognition: each block's source wording, read from the scan inside its
//! source's frame, with the glyphs of the page's other blocks there blanked
//! in the crop's median colour: a frame can reach over a neighbour's
//! lettering, which would be read as this block's. One call reads every page
//! the task holds, but for PaddleOCR-VL, which reads a block at a time.

mod model;
mod paddle_ocr_vl;
mod selection;

pub(super) use selection::selection;

use image::{DynamicImage, GrayImage, Luma, Rgb, RgbImage};
use koharu_scene::{Content, Layer, LayerId, Op, Rect, Role};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{Instrument as _, info_span};

pub use self::model::Recognizer;
use self::{model::Model, paddle_ocr_vl::PaddleOcrVl};
use super::{Member, Task, action, key, writable};
use crate::{PipelineConfig, Stage};

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[derive(specta::Type)]
pub struct RecognizerConfig {
    pub model: Recognizer,
}

/// A page's blocks, each with the scan inside its frame.
type Crops = Vec<(LayerId, DynamicImage)>;

/// A page's blocks, each with its text.
type Texts = Vec<(LayerId, String)>;

/// What the GPU thread makes of the pages' crops.
enum Reading {
    Done(Vec<Texts>),
    /// Still to do, by a model that reads off that thread.
    ToDo(PaddleOcrVl, Vec<Crops>),
}

pub(crate) async fn recognize(task: &Task, config: &PipelineConfig) -> anyhow::Result<()> {
    let members = task.members.clone();
    let read = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let mut read = Vec::new();
        for member in members {
            let _span =
                info_span!("read", stage = %Stage::Recognize, page = member.index + 1).entered();
            if let Some(crops) = crops(&member)? {
                read.push((member, crops));
            }
        }
        Ok(read)
    })
    .await??;
    if read.is_empty() {
        return Ok(());
    }
    let (members, crops): (Vec<Member>, Vec<Crops>) = read.into_iter().unzip();
    let key = key(Stage::Recognize, config).expect("a recognizer is Koharu's");
    let model = config.recognizer.model;
    let reading = task
        .inference(&members.iter().collect::<Vec<_>>(), move |models| {
            let recognizer = match models.get(&key, |device| model::load(model, device))? {
                Model::Torch(recognizer) => recognizer,
                Model::PaddleOcrVl(ocr) => return Ok(Reading::ToDo(ocr.clone(), crops)),
            };
            let counts: Vec<usize> = crops.iter().map(Vec::len).collect();
            let (blocks, images): (Vec<LayerId>, Vec<DynamicImage>) =
                crops.into_iter().flatten().unzip();
            let _span = info_span!("ocr", crops = images.len()).entered();
            let texts = recognizer.inference(&images)?;
            anyhow::ensure!(
                texts.len() == images.len(),
                "{} texts for {} blocks",
                texts.len(),
                images.len()
            );
            let mut read = blocks.into_iter().zip(texts);
            let texts: Vec<Texts> = counts
                .into_iter()
                .map(|count| read.by_ref().take(count).collect())
                .collect();
            Ok(Reading::Done(texts))
        })
        .await?;
    match reading {
        Reading::Done(texts) => {
            for (member, texts) in members.iter().zip(texts) {
                write(member, model, texts).await?;
            }
        }
        // It takes so long over a page that each is written as it's read, and
        // the other stages go on meanwhile, as they do beside a local
        // translation.
        Reading::ToDo(ocr, crops) => {
            for (member, crops) in members.iter().zip(crops) {
                let span = info_span!("ocr", crops = crops.len());
                let texts = tokio::select! {
                    texts = ocr.read(crops).instrument(span) => texts?,
                    () = member.cancel.cancelled() => continue,
                };
                write(member, model, texts).await?;
            }
        }
    }
    Ok(())
}

fn recognized(layer: &Layer, text: &str, language: &str, model: &str) -> Option<[Op; 2]> {
    let Content::Block(block) = &layer.content else {
        return None;
    };
    let mut patch = json!({"source": {"content": text, "language": language}});
    // A standalone Japanese exclamation can be drawn like an effect. Reclassify
    // only a detector-owned role on first recognition; an existing edit wins.
    if block.role == Role::Sfx
        && layer
            .attributes
            .get("koharu")
            .and_then(|data| data.get("sfx_pending_ocr"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        let word = text
            .trim()
            .trim_end_matches(['!', '！', '?', '？', '。', '…', '.']);
        let role = if matches!(word, "すごい" | "スゴイ") && matches!(language, "ja" | "und")
        {
            Role::Text
        } else {
            Role::Sfx
        };
        patch["role"] = json!(role);
    }
    Some([
        Op::UpdateLayer {
            layer: layer.id.into(),
            patch,
        },
        Op::SetAttribute {
            layer: layer.id.into(),
            namespace: "c2pa".into(),
            key: "ocr".into(),
            value: Some(action("c2pa.created", model, None)),
        },
    ])
}
/// Writes the `texts` `model` read on `member`'s page to their blocks.
async fn write(member: &Member, model: Recognizer, texts: Texts) -> anyhow::Result<()> {
    member
        .apply(Stage::Recognize, move |session| {
            let project = session.project();
            let name = model.to_string();
            let mut ops = Vec::new();
            for (block, text) in texts {
                if writable(&project, block).is_none() {
                    continue;
                }
                if let Some(pair) =
                    recognized(project.layer(block)?, &text, model.language(), &name)
                {
                    ops.extend(pair);
                }
            }
            Ok(ops)
        })
        .await
}

/// Each of the page's blocks the task works on, and the scan inside its
/// source's frame; `None` when there's none.
fn crops(member: &Member) -> anyhow::Result<Option<Crops>> {
    let Some((project, scan)) = member.scan()? else {
        return Ok(None);
    };
    let (width, height) = (scan.width(), scan.height());
    let masks: Vec<(LayerId, Rect, GrayImage)> = {
        let session = member.session.lock();
        project
            .blocks(member.page)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(id, block)| {
                let tiles = session.tiles(block.mask.id, None).ok()?;
                let (rect, mask) = tiles.coverage(width, height)?;
                Some((id, rect, mask))
            })
            .collect()
    };
    let crops: Crops = member
        .blocks(&project)
        .into_iter()
        .filter_map(|(id, block)| {
            let rect = Rect::covering(block.source.bounds()?, width, height)?;
            let mut crop = scan
                .crop_imm(rect.x as u32, rect.y as u32, rect.width, rect.height)
                .to_rgb8();
            blank(&mut crop, rect, id, &masks);
            Some((id, DynamicImage::ImageRgb8(crop)))
        })
        .collect();
    Ok((!crops.is_empty()).then_some(crops))
}

/// Blanks in `crop`, the scan over `rect`, the pixels of the other blocks'
/// `masks` that block `own`'s mask doesn't hold, in the crop's median colour.
fn blank(crop: &mut RgbImage, rect: Rect, own: LayerId, masks: &[(LayerId, Rect, GrayImage)]) {
    // Each channel's middle value, the one a sort would put at `len / 2`:
    // count the pixels of each value, then add the counts up from 0 until they
    // pass the middle. An empty crop has none, and gets white.
    let middle = crop.pixels().len() / 2;
    let median: [u8; 3] = std::array::from_fn(|channel| {
        let mut counts = [0; 256];
        for pixel in crop.pixels() {
            counts[usize::from(pixel[channel])] += 1;
        }
        let mut seen = 0;
        for (value, count) in counts.into_iter().enumerate() {
            seen += count;
            if seen > middle {
                return value as u8;
            }
        }
        u8::MAX
    });
    // The crop's pixels the other blocks' masks hold, and those `own`'s do.
    // Each mask is read only where it lies over the crop.
    let (width, height) = crop.dimensions();
    let mut others = GrayImage::new(width, height);
    let mut mine = GrayImage::new(width, height);
    for (id, at, mask) in masks {
        let held = if *id == own { &mut mine } else { &mut others };
        let (left, top) = (at.x - rect.x, at.y - rect.y);
        let columns = left.max(0)..(left + mask.width() as i32).min(width as i32);
        let rows = top.max(0)..(top + mask.height() as i32).min(height as i32);
        for y in rows {
            for x in columns.clone() {
                if mask.get_pixel((x - left) as u32, (y - top) as u32)[0] != 0 {
                    held.put_pixel(x as u32, y as u32, Luma([u8::MAX]));
                }
            }
        }
    }
    for (x, y, pixel) in crop.enumerate_pixels_mut() {
        if others.get_pixel(x, y)[0] != 0 && mine.get_pixel(x, y)[0] == 0 {
            *pixel = Rgb(median);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use koharu_scene::{Edit, Session};

    #[test]
    fn first_ocr_corrects_only_the_complete_exclamation_on_detector_owned_roles()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut session = Session::create(dir.path().join("sfx.khr"), Default::default())?;
        let cases = [
            ("すごい", true, Role::Text),
            ("スゴイ！！", true, Role::Text),
            ("すごい音", true, Role::Sfx),
            ("ん〜ッ", true, Role::Sfx),
            ("すごい", false, Role::Sfx),
            ("すごい", true, Role::Sfx),
        ];
        let mut ops =
            vec![json!({"op":"add_page","id":"$p","index":0,"size":{"width":40,"height":40}})];
        for (i, (_, pending, _)) in cases.iter().enumerate() {
            let mut layer = json!({"kind":"block","role":"sfx","source":{}});
            if *pending {
                layer["attributes"] = json!({"koharu":{"sfx_pending_ocr":true}});
            }
            ops.push(json!({"op":"add_layer","page":"$p","index":i,"layer":layer}));
        }
        session.apply(Edit {
            label: "detect".into(),
            ops: serde_json::from_value(json!(ops))?,
        })?;
        let project = session.project();
        let page = project.pages().next().unwrap();
        let recognize = |session: &mut Session, i: usize, text: &str| -> anyhow::Result<Role> {
            let id = page.layers[i].id;
            let project = session.project();
            let ops = recognized(project.layer(id)?, text, "ja", "OCR").unwrap();
            session.apply(Edit {
                label: "ocr".into(),
                ops: ops.into(),
            })?;
            let project = session.project();
            let layer = project.layer(id)?;
            assert!(
                !layer
                    .attributes
                    .get("koharu")
                    .is_some_and(|d| d.contains_key("sfx_pending_ocr"))
            );
            let Content::Block(block) = &layer.content else {
                unreachable!()
            };
            assert_eq!(block.source.content.text(), text);
            Ok(block.role)
        };
        // Confirm a detected effect before its first OCR; it must remain an effect.
        let manual = page.layers.last().unwrap().id;
        session.apply(Edit {
            label: "role".into(),
            ops: vec![Op::UpdateLayer {
                layer: manual.into(),
                patch: json!({"role":"sfx"}),
            }],
        })?;
        for (i, (text, _, expected)) in cases.into_iter().enumerate() {
            assert_eq!(recognize(&mut session, i, text)?, expected);
        }
        Ok(())
    }
}
