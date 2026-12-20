//! A project's translation from one page to the next: the history its
//! earlier pages make, and how much of it the model has room for.

use std::{collections::HashMap, sync::Arc};

use icu_locale_core::LanguageIdentifier;
use indoc::indoc;
use koharu_llm::Context;
use koharu_llm::rig::{
    completion::{Message, Usage},
    driver::DynModel,
    operation::Completion,
};
use koharu_scene::{GlossaryEntry, PageId, Project, ProjectId};
use rig_memory::estimate_tokens;
use tokio::sync::{Mutex, OwnedMutexGuard};

use super::{TranslatorConfig, model, turn};

/// A user message of the history and the model's answer to it: an earlier
/// page's texts that have a translation, and those translations as the project
/// has them now, so a fix the user made is what the model reads next.
pub(super) struct Exchange {
    page: PageId,
    pub(super) texts: Vec<String>,
    pub(super) translations: Vec<String>,
    /// The user message, the texts as a turn asks them, and the answer.
    pub(super) messages: [Message; 2],
    /// rig's estimate of the messages' tokens.
    tokens: u64,
}

/// An exchange for each page before `page`, in page order, with a translation
/// into `target`.
pub(super) fn history(
    project: &Project,
    page: PageId,
    target: &LanguageIdentifier,
) -> Vec<Exchange> {
    project
        .pages()
        .map(|before| before.id)
        .take_while(|&before| before != page)
        .filter(|&id| project.page(id).is_ok_and(|page| !page.excluded))
        .filter_map(|before| {
            let (texts, translations): (Vec<_>, Vec<_>) = project
                .blocks(before)
                .ok()?
                .into_iter()
                .filter_map(|(_, block)| {
                    let translation = block.translation.as_ref()?;
                    // One typed where the model gave none is undetermined, and
                    // the user's own.
                    let language = &translation.language;
                    if language != target && *language != LanguageIdentifier::UNKNOWN {
                        return None;
                    }
                    let (text, translated) =
                        (block.source.content.text(), translation.content.text());
                    let blank = text.trim().is_empty() || translated.trim().is_empty();
                    (!blank).then_some((text, translated))
                })
                .unzip();
            if texts.is_empty() {
                return None;
            }
            let keys = turn::keys(texts.len());
            let messages = [
                Message::user(turn::numbered(&keys, texts.iter().map(String::as_str))),
                Message::assistant(turn::numbered(
                    &keys,
                    translations.iter().map(String::as_str),
                )),
            ];
            Some(Exchange {
                page: before,
                tokens: estimate_tokens(&messages),
                texts,
                translations,
                messages,
            })
        })
        .collect()
}

/// rig's estimate of `exchanges`' tokens.
fn tokens(exchanges: &[Exchange]) -> u64 {
    exchanges.iter().map(|it| it.tokens).sum()
}

/// A project's conversation, and what it was written with.
pub(crate) struct Conversation {
    /// The model, the target, and the prompt its history was written with.
    with: Option<(String, LanguageIdentifier, String, bool, bool)>,
    pub(super) context: Context,
    /// A hosted model, connected for its first page.
    hosted: Option<DynModel<Completion>>,
    glossary: Vec<GlossaryEntry>,
    from: Option<PageId>,
    counted: Option<(u64, u64)>,
}

impl Conversation {
    pub(super) fn new() -> Self {
        Self {
            with: None,
            context: Context::with_instructions(indoc! {"
                Summarize the manga translation for the next pages. Do not translate new text.
                Keep translated character names and speech patterns, recurring terms and their translations,
                and a brief account of the story so far."}),
            hosted: None,
            glossary: Vec::new(),
            from: None,
            counted: None,
        }
    }

    /// Starts again unless its history was written with `config`'s model,
    /// target, and instructions.
    pub(super) fn keep(&mut self, config: &TranslatorConfig, glossary: &[GlossaryEntry]) {
        let with = (
            config.model.clone(),
            config.target.clone(),
            config.instructions.clone(),
            config.vision,
            config.fast_sfx,
        );
        if self.with.as_ref() != Some(&with) || self.glossary != glossary {
            *self = Self::new();
            self.with = Some(with);
            self.glossary = glossary.to_vec();
        }
    }

    /// The hosted model `config` names, connected for the first page.
    pub(super) async fn hosted(
        &mut self,
        config: &TranslatorConfig,
    ) -> anyhow::Result<DynModel<Completion>> {
        if let Some(model) = &self.hosted {
            return Ok(model.clone());
        }
        let model = model::load(&config.model, config.vision).await?;
        self.hosted = Some(model.clone());
        Ok(model)
    }
    /// The newest of `history` to send beside what rig estimates at `asked`
    /// tokens: from where it started last time, while that leaves `model`'s
    /// reserve free; otherwise, or before anything was counted, as many exchanges
    /// as a compaction keeps of a conversation.
    pub(super) fn window<'h>(
        &self,
        history: &'h [Exchange],
        asked: u64,
        model: &DynModel<Completion>,
    ) -> &'h [Exchange] {
        let start = self
            .from
            .and_then(|from| history.iter().position(|it| it.page == from))
            .unwrap_or(0);
        let window = &history[start..];
        let Some(spec) = model.spec() else {
            return window;
        };
        let Some(limit) = spec.input_limit() else {
            return window;
        };
        let settings = koharu_llm::compaction(spec);
        let full = settings.should_compact(self.scaled(tokens(window) + asked), limit.into());
        if self.counted.is_some() && !full {
            return window;
        }
        (0..=window.len())
            .map(|start| &window[start..])
            .find(|newest| self.scaled(tokens(newest)) <= settings.keep_recent_tokens)
            .unwrap_or_default()
    }

    /// Records a request that sent `sent` of `window` beside what rig
    /// estimates at `asked` tokens, and the `usage` the provider counted. A
    /// window halved for room moves on; one left out for what it holds
    /// doesn't.
    pub(super) fn record(
        &mut self,
        window: &[Exchange],
        sent: &[Exchange],
        asked: u64,
        usage: &Usage,
    ) {
        self.from = sent.first().or(window.first()).map(|it| it.page);
        if let Some(counted) = usage.input_tokens {
            self.counted = Some((counted, (asked + tokens(sent)).max(1)));
        }
    }

    /// `estimate` as the provider counts, by how the last request's count
    /// compares with rig's estimate of it.
    fn scaled(&self, estimate: u64) -> u64 {
        match self.counted {
            Some((counted, estimated)) => estimate.saturating_mul(counted) / estimated,
            None => estimate,
        }
    }
}

/// Each open project's conversation, which a translation holds while it
/// runs, so a project's pages go through it one at a time.
#[derive(Default)]
pub(crate) struct Conversations(HashMap<ProjectId, Arc<Mutex<Conversation>>>);

impl Conversations {
    /// Whether a translation holds `project`'s conversation.
    pub(crate) fn busy(&self, project: ProjectId) -> bool {
        self.0
            .get(&project)
            .is_some_and(|conversation| conversation.try_lock().is_err())
    }

    /// `project`'s conversation for a translation to hold, a new one the
    /// first time; `None` while another holds it.
    pub(crate) fn lock(&mut self, project: ProjectId) -> Option<OwnedMutexGuard<Conversation>> {
        let conversation = self
            .0
            .entry(project)
            .or_insert_with(|| Arc::new(Mutex::new(Conversation::new())));
        Arc::clone(conversation).try_lock_owned().ok()
    }

    /// Forgets `project`'s conversation; a translation holding it drops it
    /// when it ends.
    pub(crate) fn close(&mut self, project: ProjectId) {
        self.0.remove(&project);
    }
}
