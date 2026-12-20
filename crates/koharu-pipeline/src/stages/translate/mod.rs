//! Translation in project reading order, with one conversation per open project.

mod batch;
mod conversation;
mod fast;
pub use fast::SfxGlossary;
pub(super) mod model;
mod placement;
mod rules;
mod turn;

use std::collections::HashMap;

use anyhow::{Context as _, Result, ensure};
use base64::Engine as _;
use icu_experimental::displaynames::{
    DisplayNamesOptions, DisplayNamesPreferences,
    multi::{LanguageDisplayNames, LocaleDisplayNamesFormatter},
};
use icu_locale::LocaleExpander;
use icu_locale_core::{LanguageIdentifier, Locale, langid, subtags::language};
use indoc::formatdoc;
use koharu_llm::rig::{completion::Reasoning, driver::DynModel};
use koharu_scene::{GlossaryEntry, LayerId, Op, PageId, Project};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::{Value, json};
use tokio::sync::OwnedMutexGuard;
use tracing::{Instrument as _, info_span};

pub(crate) use self::conversation::{Conversation, Conversations};
use self::turn::Turn;
use super::{Member, Stopped, Task, action, key, writable};
use crate::{PipelineConfig, Stage};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
#[derive(specta::Type)]
pub struct TranslatorConfig {
    /// A `vendor/model` reference, as koharu-llm connects one.
    pub model: String,
    /// A language CLDR names in English.
    #[serde(deserialize_with = "target")]
    #[specta(type = String)]
    pub target: LanguageIdentifier,
    /// The user's own instructions to the model, in any language and form,
    /// such as a name's spelling or the tone; they follow Koharu's own system
    /// prompt as written, and can't replace it.
    pub instructions: String,
    /// Whether each page's turn shows the model the page itself beside its
    /// texts, as an image goes with a chat message to OpenAI's and Gemini's
    /// models; a model that reads no images goes without it.
    pub vision: bool,
    /// Translate repeated sound effects using the global sound-effect glossary.
    pub fast_sfx: bool,
    /// How much the model reasons before it answers: off, or one of rig's
    /// portable levels after OpenAI's `reasoning_effort`, written as one word;
    /// the model's own default when unset. rig refuses off for a model that
    /// can't stop reasoning.
    #[serde(with = "koharu_llm::reasoning")]
    #[specta(type = Option<String>)]
    pub reasoning: Option<Reasoning>,
    /// Maximum generated tokens per translation request, including reasoning.
    pub max_output_tokens: Option<std::num::NonZeroU32>,
}

impl Default for TranslatorConfig {
    fn default() -> Self {
        Self {
            // On 16 Blue Archive pages 9B read names and meaning that 2B
            // missed, such as Shale for シャーレ where 2B wrote "tray", at
            // about twice the decoding time.
            model: "koharu/index-translate-9b".to_owned(),
            target: langid!("en"),
            instructions: String::new(),
            vision: false,
            fast_sfx: false,
            reasoning: None,
            max_output_tokens: None,
        }
    }
}

impl TranslatorConfig {
    pub(crate) fn batches_pages(&self) -> bool {
        !self.vision
            && self
                .model
                .split_once('/')
                .is_some_and(|(vendor, id)| koharu_llm::go_deepseek_id(vendor, id))
    }
}

/// The system prompt: Index-Translate's structured-data template in English,
/// as bilibili/Index-Translate's `docs/prompts.md` gives it
/// (93ac63774d1c6939aec05e6f0f191bf90f225365, Apache-2.0), for the JSON the
/// answer is parsed by; then the user's instructions as they wrote them,
/// whatever their form.
fn system(config: &TranslatorConfig) -> Result<String> {
    let template = formatdoc! {"
        Translate the manga text in each message into {target}. Each message is a page's texts as a JSON object, numbered in reading order: translate only the values, keeping the same keys. Each output value must translate only the source text at the same key. Use the other values only to understand the context. Keep incomplete sentences, separate dialogue bubbles, and sound effects in their own values, even when several consecutive values are related. Return a non-empty translation for every input value and output only the translated JSON.",
        target = name(&config.target)?,
    };
    Ok(match config.instructions.trim() {
        "" => template,
        instructions => formatdoc! {"
            {template}

            {instructions}",
            template = template,
            instructions = instructions,
        },
    })
}

fn target<'de, D: Deserializer<'de>>(deserializer: D) -> Result<LanguageIdentifier, D::Error> {
    let target = LanguageIdentifier::deserialize(deserializer)?;
    name(&target).map_err(D::Error::custom)?;
    Ok(target)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TextAnswer {
    text: String,
    reason: Option<String>,
}

impl From<String> for TextAnswer {
    fn from(text: String) -> Self {
        Self { text, reason: None }
    }
}

const REVIEW_INSTRUCTION: &str = "If the available context leaves a material ambiguity in meaning, speaker, name, OCR reading, or sound effect, provide your best translation and a concise concrete review reason in the target language. Flag only items that actually need a human decision.";

/// A page's texts, and the page as a JPEG in base 64 when the model sees it.
struct Page {
    /// Each block and its source's language.
    blocks: Vec<(LayerId, LanguageIdentifier)>,
    texts: Vec<String>,
    image: Option<String>,
    glossary: Vec<GlossaryEntry>,
    effective: Vec<GlossaryEntry>,
    history: Vec<conversation::Exchange>,
    kept: Vec<(LayerId, LanguageIdentifier, TextAnswer)>,
}

pub(crate) async fn translate(
    task: &mut Task,
    config: &PipelineConfig,
    mut conversation: OwnedMutexGuard<Conversation>,
) -> Result<()> {
    if config.translator.fast_sfx {
        fast::translate(task, config, &mut conversation).await?;
        if task.members.is_empty() {
            return Ok(());
        }
    }
    if config.translator.batches_pages() {
        return batch::translate(task, config, &mut conversation).await;
    }
    let member = &task.members[0];
    let translator = config.translator.clone();
    let global = config.glossary.clone();
    let read_global = global.clone();
    let (read, vision, target) = (member.clone(), translator.vision, translator.target.clone());
    let page = tokio::task::spawn_blocking(move || {
        let _span = info_span!("read", stage = %Stage::Translate, page = read.index + 1).entered();
        page(&read, vision, &read_global, &target)
    })
    .await??;
    let Some(page) = page else {
        return Ok(());
    };
    let Page {
        blocks,
        texts,
        image,
        glossary,
        effective,
        kept,
        history,
    } = page;
    if texts.is_empty() {
        return member
            .apply(Stage::Translate, move |session| {
                let project = session.project();
                ensure!(
                    project.glossary() == glossary,
                    "the project's glossary changed during translation"
                );
                written(&project, kept, &translator, &global)
            })
            .await;
    }
    let conversation = &mut *conversation;
    conversation.keep(&translator, &effective);
    let model = translation_model(task, config, conversation).await?;
    let turn = Turn::new(
        system(&translator)?,
        &texts,
        blocks.iter().map(|(layer, _)| *layer),
        &effective,
        image.as_deref(),
        &translator,
        &member.cancel,
    );
    let Some(translations) = turn
        .take(Some((conversation, &history)), &model)
        .instrument(info_span!("llm", texts = texts.len()))
        .await?
    else {
        return Err(Stopped.into());
    };
    let translated: Vec<_> = blocks
        .iter()
        .cloned()
        .zip(translations)
        .map(|((block, source), text)| (block, source, text))
        .chain(kept)
        .collect();
    let (translated, patches) = tokio::task::spawn_blocking({
        let member = member.clone();
        let target = translator.target.clone();
        let global = global.clone();
        move || -> Result<_> {
            let project = member.session.lock().project();
            let patches = placement_patches(&project, &translated, &target, &global)?;
            Ok((translated, patches))
        }
    })
    .await??;
    member
        .apply(Stage::Translate, move |session| {
            let project = session.project();
            ensure!(
                project.glossary() == glossary,
                "the project's glossary changed during translation"
            );
            for ((id, language), source) in blocks.iter().zip(texts) {
                let Some(block) = writable(&project, *id) else {
                    continue;
                };
                ensure!(
                    block.source.language == *language && block.source.content.text() == source,
                    "source text changed during translation"
                );
            }
            applied(&project, translated, &translator, &global, patches)
        })
        .await
}

async fn translation_model(
    task: &Task,
    config: &PipelineConfig,
    conversation: &mut Conversation,
) -> Result<DynModel<koharu_llm::rig::operation::Completion>> {
    let translator = &config.translator;
    let member = &task.members[0];
    Ok(match key(Stage::Translate, config) {
        // A local model loads on the GPU thread, which only hands it over:
        // its engine runs on a thread of its own, so the turn waits off the
        // GPU thread, and the other stages go on.
        Some(key) => {
            let (reference, images) = (translator.model.clone(), translator.vision);
            task.inference(&[member], move |models| {
                let model = models.get(&key, |_| model::load(&reference, images))?;
                Ok(DynModel::clone(model))
            })
            .await?
        }
        None => {
            task.started(&[member]);
            conversation.hosted(translator).await?
        }
    })
}

/// The page's texts the task works on, and the page itself when the model
/// sees it; `None` when it has no text.
fn page(
    member: &Member,
    vision: bool,
    global: &[GlossaryEntry],
    target: &LanguageIdentifier,
) -> Result<Option<Page>> {
    // A page with no scan, such as a blank one with typed text, goes
    // without its image.
    let seen = if vision { member.scan()? } else { None };
    let (project, image) = match seen {
        Some((project, scan)) => (project, Some(sight(&scan)?)),
        None => (member.session.lock().project(), None),
    };
    let mut kept = Vec::new();
    let (blocks, texts): (Vec<_>, Vec<_>) = member
        .blocks(&project)
        .into_iter()
        .filter_map(|(id, block)| {
            let text = block.source.content.text();
            if text.trim().is_empty() {
                return None;
            }
            let language = block.source.language.clone();
            if project.keeps_original(global, id, &text) {
                kept.push((id, language, text.into()));
                return None;
            }
            Some(((id, language), text))
        })
        .unzip();
    Ok((!texts.is_empty() || !kept.is_empty()).then_some(Page {
        blocks,
        texts,
        image,
        glossary: project.glossary().to_vec(),
        effective: project
            .effective_glossary(global)
            .into_iter()
            .cloned()
            .collect(),
        kept,
        history: conversation::history(&project, member.page, target),
    }))
}

/// The longest side of the page a model sees, in pixels: about 1,120 image
/// tokens to Index-Translate, above the 1,024 llama.cpp asks of Qwen-VL
/// models, where the whole scan took 4,050 and read no better.
const SIGHT: u32 = 1280;

/// `scan` at `SIGHT` as a JPEG in base 64. Each pixel averages the scan's
/// under it: a fraction of Lanczos's time, and the page is on the
/// translation's critical path.
fn sight(scan: &image::DynamicImage) -> Result<String> {
    let page = scan.thumbnail(SIGHT, SIGHT).to_rgb8();
    let mut bytes = Vec::new();
    page.write_to(
        &mut std::io::Cursor::new(&mut bytes),
        image::ImageFormat::Jpeg,
    )?;
    Ok(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// Places translations together by page so they can stay clear of each other.
fn placement_patches(
    project: &Project,
    translated: &[(LayerId, LanguageIdentifier, TextAnswer)],
    target: &LanguageIdentifier,
    global: &[GlossaryEntry],
) -> Result<HashMap<LayerId, Value>> {
    let mut pages = HashMap::<PageId, Vec<(LayerId, String)>>::new();
    for (id, _, answer) in translated {
        let Some(block) = writable(project, *id) else {
            continue;
        };
        let source = block.source.content.text();
        if project.keeps_original(global, *id, &source)
            || (answer.reason.is_none() && answer.text.trim() == source.trim())
        {
            continue;
        }
        let (page, _) = project.parent(*id)?;
        pages
            .entry(page.id)
            .or_default()
            .push((*id, answer.text.clone()));
    }
    let mut patches = HashMap::new();
    for (page, translations) in pages {
        patches.extend(placement::place(project, page, &translations, target)?);
    }
    Ok(patches)
}

fn written(
    project: &Project,
    translated: Vec<(LayerId, LanguageIdentifier, TextAnswer)>,
    config: &TranslatorConfig,
    global: &[GlossaryEntry],
) -> Result<Vec<Op>> {
    let patches = placement_patches(project, &translated, &config.target, global)?;
    applied(project, translated, config, global, patches)
}

fn applied(
    project: &Project,
    translated: Vec<(LayerId, LanguageIdentifier, TextAnswer)>,
    config: &TranslatorConfig,
    global: &[GlossaryEntry],
    mut patches: HashMap<LayerId, Value>,
) -> Result<Vec<Op>> {
    let target = &config.target;
    let mut ops = Vec::new();
    for (id, source, answer) in translated {
        let Some(block) = writable(project, id) else {
            continue;
        };
        let source_text = block.source.content.text();
        let preserved = project.keeps_original(global, id, &source_text);
        let unchanged = answer.reason.is_none() && answer.text.trim() == source_text.trim();
        let review = answer
            .reason
            .map(|reason| json!({"source":source_text, "translation":answer.text,"reason":reason}));
        if review.is_some()
            || project
                .layer(id)?
                .attributes
                .get("koharu")
                .is_some_and(|attrs| attrs.contains_key("translation_review"))
        {
            ops.push(Op::SetAttribute {
                layer: id.into(),
                namespace: "koharu".into(),
                key: "translation_review".into(),
                value: review,
            });
        }
        ops.push(Op::SetAttribute {
            layer: id.into(),
            namespace: "koharu".into(),
            key: "translation_unchanged".into(),
            value: (unchanged && !preserved)
                .then(|| crate::resume::unchanged_translation(&source_text, target)),
        });
        if preserved || unchanged {
            ops.push(Op::UpdateLayer {
                layer: id.into(),
                patch: json!({"translation": null, "cleanup": {"visible": false}}),
            });
            continue;
        }
        let Some(patch) = patches.remove(&id) else {
            continue;
        };
        ops.push(Op::SetText {
            layer: id.into(),
            text: answer.text,
        });
        ops.push(Op::UpdateLayer {
            layer: id.into(),
            patch,
        });
        ops.push(Op::UpdateLayer {
            layer: id.into(),
            patch: json!({"translation": {"language": target}, "cleanup": {"visible": true}}),
        });
        let parameters = json!({"sourceLanguage": source, "targetLanguage": target});
        ops.push(Op::SetAttribute {
            layer: id.into(),
            namespace: "c2pa".into(),
            key: "translation".into(),
            value: Some(action("c2pa.translated", &config.model, Some(parameters))),
        });
    }
    Ok(ops)
}

/// The target as it's named: Chinese by its script, which its region implies,
/// and another language without a region its language implies, as ja-JP is
/// Japanese.
fn named(target: &LanguageIdentifier) -> LanguageIdentifier {
    let mut target = target.clone();
    let expander = LocaleExpander::new_extended();
    if target.language == language!("zh") {
        expander.maximize(&mut target);
        target.region = None;
    } else {
        expander.minimize(&mut target);
    }
    target
}

/// The target as PLaMo 3 Translate's chat template reads `target_lang`: the
/// language and the script it's [`named`] by, in lower case, such as `zh-hans`.
fn target_lang(target: &LanguageIdentifier) -> String {
    let mut target = named(target);
    target.region = None;
    target.to_string().to_ascii_lowercase()
}

/// The target's plain English name from CLDR, such as Simplified Chinese, as
/// it's [`named`]. A language CLDR doesn't name fails, rather than going in as
/// its tag.
fn name(target: &LanguageIdentifier) -> Result<String> {
    let target = named(target);
    let english = DisplayNamesPreferences::from(&langid!("en"));
    let options = DisplayNamesOptions::default();
    let languages = LanguageDisplayNames::try_new(english, options)
        .context("couldn't load CLDR's language names")?;
    ensure!(
        languages.of(target.language).is_some(),
        "CLDR has no English name for {target}"
    );
    let locales = LocaleDisplayNamesFormatter::try_new(english, options)
        .context("couldn't load CLDR's locale names")?;
    Ok(locales.of(&Locale::from(target)).into_owned())
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use koharu_scene::{Edit, Session};

    use super::*;

    #[test]
    fn a_balloon_locked_while_translating_leaves_the_others_their_translation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut session =
            Session::create(dir.path().join("test.khr"), koharu_scene::Meta::default())?;
        let block = |x: f64| {
            json!({"kind": "block", "source": {
                "content": "猫", "language": "ja",
                "frame": {"box": {"bounds": {"x": x, "y": 20.0, "width": 40.0, "height": 120.0}}},
            }})
        };
        session.apply(Edit {
            label: "test".to_owned(),
            ops: serde_json::from_value(json!([
                {"op": "add_page", "id": "$p", "index": 0, "size": {"width": 400, "height": 400}},
                {"op": "add_layer", "id": "$balloon", "page": "$p", "index": 0,
                    "layer": {"kind": "balloon", "outline": "M0 0 L200 0 L200 160 L0 160 Z"}},
                {"op": "add_layer", "page": "$p", "parent": "$balloon", "index": 0,
                    "layer": block(20.0)},
                {"op": "add_layer", "page": "$p", "index": 1, "layer": block(220.0)},
                // The lock comes on after the translator read the page.
                {"op": "update_layer", "layer": "$balloon", "patch": {"locked": true}},
            ]))?,
        })?;
        let project = session.project();
        let page = project.pages().next().context("a page")?.id;
        let translated = project
            .blocks(page)?
            .into_iter()
            .map(|(block, _)| (block, langid!("ja"), TextAnswer::from("Cat".to_owned())))
            .collect();
        let ops = written(&project, translated, &TranslatorConfig::default(), &[])?;
        session.apply(Edit {
            label: "translate".to_owned(),
            ops,
        })?;
        let translations: Vec<Option<String>> = session
            .project()
            .blocks(page)?
            .into_iter()
            .map(|(_, block)| block.translation.as_ref().map(|text| text.content.text()))
            .collect();
        assert_eq!(translations, [None, Some("Cat".to_owned())]);
        Ok(())
    }

    #[test]
    fn a_language_cldr_doesnt_name_fails() {
        let language = LanguageIdentifier::try_from_str("xx").expect("a tag");
        assert!(name(&language).is_err());
    }

    #[test]
    fn instructions_follow_the_whole_template() {
        let template = system(&TranslatorConfig::default()).expect("English names it");
        let config = TranslatorConfig {
            instructions: indoc! {"

                シャーレはSchaleと訳す。

                敬称は残す。

            "}
            .to_owned(),
            ..Default::default()
        };
        assert_eq!(
            system(&config).expect("English names it"),
            formatdoc! {"
                {template}

                シャーレはSchaleと訳す。

                敬称は残す。",
                template = template,
            }
        );
    }
}
