//! A page's turn of the conversation.

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use futures::future::join_all;
use koharu_llm::{
    KOHARU, PromptError,
    rig::{
        completion::{
            Message, Usage,
            message::{DocumentSourceKind, Image, ImageMediaType, UserContent},
        },
        driver::DynModel,
        operation::Completion,
        structured_output::json_in_text,
    },
};
use koharu_scene::{GlossaryEntry, GlossaryKind, LayerId};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::{Conversation, REVIEW_INSTRUCTION, TextAnswer, conversation::Exchange, rules::Rules};

const PROTECTED_BATCH_LINES: usize = 4;
const INDEPENDENT_HOSTED_WORKERS: usize = 4;

struct Batch<'a> {
    system: String,
    input: String,
    keys: Vec<String>,
    rules: Rules<'a>,
}
use crate::stages::Failed;

pub(super) struct Turn<'a> {
    system: String,
    layers: Vec<LayerId>,
    glossary: &'a [GlossaryEntry],
    texts: &'a [String],
    /// The page, which the model sees with its texts.
    image: Option<&'a str>,
    translator: &'a super::TranslatorConfig,
    cancel: &'a CancellationToken,
}

impl<'a> Turn<'a> {
    pub(super) fn new(
        system: String,
        texts: &'a [String],
        layers: impl ExactSizeIterator<Item = LayerId>,
        glossary: &'a [GlossaryEntry],
        image: Option<&'a str>,
        translator: &'a super::TranslatorConfig,
        cancel: &'a CancellationToken,
    ) -> Self {
        Self {
            system,
            layers: layers.collect(),
            glossary,
            texts,
            image,
            translator,
            cancel,
        }
    }

    /// Translates this page using preceding project pages for context.
    pub(super) async fn take(
        self,
        conversation: Option<(&mut Conversation, &[Exchange])>,
        model: &DynModel<Completion>,
    ) -> Result<Option<Vec<TextAnswer>>> {
        let source_keys = keys(self.texts.len());
        let isolated = model.spec().is_some_and(koharu_llm::go_deepseek);
        let protected = self.glossary.iter().any(|entry| {
            entry.kind == GlossaryKind::Preserve
                && self
                    .layers
                    .iter()
                    .zip(self.texts)
                    .any(|(&layer, text)| entry.applies_to(layer) && entry.matches(text))
        });
        let width = if conversation.is_none() {
            self.texts.len().max(1)
        } else if isolated {
            1
        } else if protected {
            PROTECTED_BATCH_LINES
        } else {
            self.texts.len().max(1)
        };
        let batches: Vec<_> = self
            .layers
            .chunks(width)
            .zip(source_keys.chunks(width).zip(self.texts.chunks(width)))
            .map(|(layers, (keys, texts))| {
                let mut system = self.system.clone();
                let (rules, fields) = Rules::prepare(
                    self.glossary,
                    layers.iter().copied().zip(keys.iter().zip(texts)),
                    &mut system,
                );
                let (keys, values): (Vec<_>, Vec<_>) = fields.into_iter().unzip();
                let input = numbered(&keys, values.into_iter());
                Batch {
                    system,
                    input,
                    keys,
                    rules,
                }
            })
            .collect();

        let Some((conversation, history)) = conversation else {
            return self.independent(&batches, model, 1).await;
        };
        if isolated {
            // Only the image-enabled route reaches this branch for Go DeepSeek.
            // Text-only runs use the multi-page batch protocol.
            return self
                .independent(&batches, model, INDEPENDENT_HOSTED_WORKERS)
                .await;
        }

        if protected {
            // Fragment identifiers are local to each batch.
            let workers = if model.spec().is_some_and(|s| s.provider.vendor() != KOHARU) {
                2
            } else {
                1
            };
            return self.independent(&batches, model, workers).await;
        }
        let batch = &batches[0];
        let asked = rig_memory::estimate_tokens(&[
            Message::user(batch.system.clone()),
            Message::user(batch.input.clone()),
        ]);
        let window = conversation.window(history, asked, model);
        let Some((mut translations, sent, usage)) = self.ask(batch, model, window).await? else {
            return Ok(None);
        };
        if self.echoes(&translations, window.last()) {
            let Some((again, _, _)) = self.ask(batch, model, &[]).await? else {
                return Ok(None);
            };
            translations = again;
        }
        conversation.record(window, sent, asked, &usage);
        Ok(Some(translations))
    }

    async fn independent(
        &self,
        batches: &[Batch<'_>],
        model: &DynModel<Completion>,
        workers: usize,
    ) -> Result<Option<Vec<TextAnswer>>> {
        let mut translations = Vec::with_capacity(self.texts.len());

        for wave in batches.chunks(workers) {
            let mut requests = Vec::with_capacity(wave.len());
            for batch in wave {
                requests.push(async move { self.ask(batch, model, &[]).await });
            }
            for result in join_all(requests).await {
                let Some((lines, _, _)) = result? else {
                    return Ok(None);
                };
                translations.extend(lines);
            }
        }
        Ok(Some(translations))
    }

    /// Returns the translations, the history sent and the provider's usage.
    async fn ask<'h>(
        &self,
        batch: &Batch<'_>,
        model: &DynModel<Completion>,
        mut history: &'h [Exchange],
    ) -> Result<Option<(Vec<TextAnswer>, &'h [Exchange], Usage)>> {
        if batch.keys.is_empty() {
            return Ok(Some((batch.rules.restore(&[]), &[], Usage::default())));
        }
        let mut content = Vec::new();
        if let Some(image) = self.image
            && model.spec().is_some_and(|spec| spec.input.image)
        {
            content.push(UserContent::Image(Image {
                data: DocumentSourceKind::Base64(image.to_owned()),
                media_type: Some(ImageMediaType::JPEG),
                detail: None,
                native: None,
            }));
        }
        content.push(UserContent::text(batch.input.clone()));
        let prompt = Message::from(content);
        let schema = schema(&batch.keys)?;
        let mut system = format!(
            "{}\n{} For a flagged key only, use an object with two fields, translation and reason, in place of a plain string. For all other keys return a string.",
            batch.system, REVIEW_INSTRUCTION
        );
        let mut retry = false;

        let mut warmer = None;
        let mut remedies_left: Option<std::slice::Iter<'_, Remedy>> = None;
        loop {
            let mut builder = koharu_llm::answers(model, schema.clone(), self.translator.reasoning);
            if let Some(limit) = self.translator.output_limit(model.spec()) {
                builder = builder.max_tokens(u64::from(limit));
            }
            // PLaMo reads the template target. Hosted providers reject this parameter.
            if model
                .spec()
                .is_some_and(|spec| spec.provider.vendor() == KOHARU)
            {
                builder = builder.additional_params(
                    json!({"target_lang":super::target_lang(&self.translator.target)}),
                );
            }
            let agent = builder.preamble(&system).build();
            let mut request = agent.prompt(prompt.clone());
            request = request.history(
                history
                    .iter()
                    .flat_map(|exchange| exchange.messages.iter().cloned()),
            );
            if let Some(temperature) = warmer {
                request = request.temperature(temperature);
            }
            let response = tokio::select! {
                response = koharu_llm::complete(model, request) => response,
                () = self.cancel.cancelled() => return Ok(None),
            };
            let response = match response {
                Ok(response) => response,
                Err(error) => {
                    let next = remedies_left
                        .get_or_insert_with(|| remedies(&error, model, history).iter())
                        .next();
                    let Some(remedy) = next else {
                        return Err(failure(error));
                    };
                    tracing::info!(?remedy, "asking the page again");
                    match remedy {
                        Remedy::Alone => history = &[],
                        Remedy::Compacted => history = &history[history.len().div_ceil(2)..],
                        Remedy::Warmer(temperature) => warmer = Some(*temperature),
                    }
                    continue;
                }
            };
            match answers(&response.output(), &batch.keys) {
                Ok(fragments) => {
                    let usage = response
                        .completion_calls
                        .first()
                        .map_or_else(Usage::default, |call| call.usage);
                    return Ok(Some((batch.rules.restore(&fragments), history, usage)));
                }
                Err(error) if !retry => {
                    tracing::warn!(%error, "retrying page after invalid translation output");
                    system.push_str(&format!(
                        "\n\nThe previous answer failed validation: {error}. Regenerate the complete JSON from the supplied input. Return a valid translation for every input key, including each numbered fragment."
                    ));
                    retry = true;
                }
                Err(error) => return Err(Failed(error).into()),
            }
        }
    }

    /// Whether `translations` repeat the `last` page's, in order, for at least
    /// two texts and half of them, though the texts differ.
    fn echoes(&self, translations: &[TextAnswer], last: Option<&Exchange>) -> bool {
        let Some(Exchange {
            texts,
            translations: answers,
            ..
        }) = last
        else {
            return false;
        };
        let same = translations
            .iter()
            .zip(answers)
            .filter(|(new, old)| &new.text == *old)
            .count();
        texts.as_slice() != self.texts && same >= 2 && 2 * same >= translations.len()
    }
}

/// Why a page got no answer it can take, which is the page's alone: a request
/// that failed otherwise would fail for the next page too.
enum Refusal {
    /// The provider blocked the page, or its answer, for its content.
    Blocked,
    /// The page doesn't fit the model's window.
    TooLong,
    /// The answer was cut off.
    CutOff,
    /// The answer doesn't fit the page.
    Misfit,
}

impl Refusal {
    fn of(error: &PromptError) -> Option<Self> {
        match error {
            PromptError::Report(report) if report.refusal => Some(Self::Blocked),
            PromptError::Report(report) if report.is_context_overflow() => Some(Self::TooLong),
            // rig words an answer that was cut off as a cancelled run.
            PromptError::Cancelled { .. } => Some(Self::CutOff),
            PromptError::OutputSchemaMismatch { .. } => Some(Self::Misfit),
            _ => None,
        }
    }
}

/// How a page that got no answer is asked again.
#[derive(Debug)]
enum Remedy {
    /// Without the history.
    Alone,
    /// With the history compacted to fit the model.
    Compacted,
    /// At a temperature above the model's own.
    Warmer(f64),
}

/// How a page `error` left without an answer is asked again, in turn.
fn remedies(
    error: &PromptError,
    model: &DynModel<Completion>,
    history: &[Exchange],
) -> &'static [Remedy] {
    let spec = model.spec();
    match Refusal::of(error) {
        // A local model decodes greedily, and would answer the same way, such
        // as one that kept repeating itself. OpenAI's Whisper falls back so
        // (`decode_with_fallback`, whisper/transcribe.py at 86098128).
        Some(Refusal::CutOff) if spec.is_some_and(|it| it.provider.vendor() == KOHARU) => {
            &[Remedy::Warmer(0.4), Remedy::Warmer(0.8)]
        }
        _ if history.is_empty() => &[],
        // The history may be what's blocked.
        Some(Refusal::Blocked) => &[Remedy::Alone],
        Some(Refusal::TooLong) => &[Remedy::Compacted],
        // A model that doesn't say its window cuts an answer off at its end.
        Some(Refusal::CutOff) if spec.is_none_or(|it| it.input_limit().is_none()) => {
            &[Remedy::Alone]
        }
        _ => &[],
    }
}

/// `error`, as its page's alone when the page was refused.
fn failure(error: PromptError) -> anyhow::Error {
    let refused = Refusal::of(&error).is_some();
    let error = match error {
        PromptError::Cancelled { reason, .. } => anyhow!(reason),
        error => error.into(),
    };
    match refused {
        true => Failed(error).into(),
        false => error,
    }
}

/// A key for each of `count` texts, numbered from 1 and padded to one width,
/// so they sort in reading order wherever an object's keys are sorted.
pub(super) fn keys(count: usize) -> Vec<String> {
    let width = count.to_string().len();
    (1..=count)
        .map(|number| format!("{number:0width$}"))
        .collect()
}

/// The page as a JSON object of `keys` to `texts`, a text a line, in order.
pub(super) fn numbered<'t>(keys: &[String], texts: impl Iterator<Item = &'t str>) -> String {
    let lines = keys
        .iter()
        .zip(texts)
        .map(|(key, text)| format!("  {}: {}", json!(key), json!(text)))
        .collect::<Vec<_>>();
    format!("{{\n{}\n}}", lines.join(",\n"))
}

/// Every input key requires a translation. Flagged results carry a reason alongside the text.
fn schema(keys: &[String]) -> Result<schemars::Schema> {
    let output_value = json!({"anyOf": [
        {"type": "string"},
        {
            "type": "object",
            "properties": {"translation": {"type":"string"}, "reason": {"type":"string"}},
            "required": ["translation", "reason"],
            "additionalProperties": false
        }
    ]});
    let properties: Map<String, Value> = keys
        .iter()
        .map(|key| (key.clone(), output_value.clone()))
        .collect();
    schemars::Schema::try_from(json!({
        "type": "object",
        "properties": properties,
        "required": keys,
        "additionalProperties": false,
    }))
    .context("the answer's schema isn't valid")
}

/// The translation for each of `keys` in `answer`, which must hold exactly
/// those keys, each a text that isn't blank. A model asked in its prompt can
/// write prose or a code fence around it.
fn answers(answer: &str, keys: &[String]) -> Result<Vec<TextAnswer>> {
    let mut answer: Map<String, Value> =
        json_in_text(answer).context("the answer isn't a JSON object")?;
    let translations = keys
        .iter()
        .map(|key| match answer.remove(key) {
            Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.into()),
            Some(Value::Object(mut flagged)) => {
                let Some(Value::String(text)) = flagged.remove("translation") else {
                    bail!("missing translation for {key}")
                };
                let Some(Value::String(reason)) = flagged.remove("reason") else {
                    bail!("missing review reason for {key}")
                };
                ensure!(
                    flagged.is_empty() && !text.trim().is_empty() && !reason.trim().is_empty(),
                    "invalid flagged translation for {key}"
                );
                Ok(TextAnswer {
                    text,
                    reason: Some(reason.trim().into()),
                })
            }
            Some(Value::String(_)) => bail!("the answer leaves text {key} blank"),
            Some(_) => bail!("the answer for text {key} isn't text"),
            None => bail!("the answer leaves text {key} out"),
        })
        .collect::<Result<Vec<_>>>()?;
    ensure!(answer.is_empty(), "the answer has texts the page doesn't");
    Ok(translations)
}

#[cfg(test)]
mod tests {
    use indoc::indoc;
    use koharu_llm::rig::completion::FinishReason;
    use rig_core::{
        catalog::ModelSpec,
        providers::registry::ProviderId,
        test_utils::{MockCompletionModel, MockTurn},
    };

    use super::*;

    #[tokio::test]
    async fn a_local_answer_cut_off_is_asked_for_again_sampled() -> Result<()> {
        let mock = MockCompletionModel::from_turns([
            MockTurn::text(r#"{"1": "Aaaaaa"#).with_finish_reason(FinishReason::Length),
            MockTurn::text(r#"{"1": "Argh!"}"#),
        ])
        .priced_as(ModelSpec::new(ProviderId::declare(KOHARU)?, "mock"));
        let texts = ["ぎゃああ".to_owned()];
        let cancel = CancellationToken::new();
        let translator = super::super::TranslatorConfig::default();
        let layer = LayerId(koharu_scene::Uuid::nil());
        let answer = Turn::new(
            "Translate.".to_owned(),
            &texts,
            [layer].into_iter(),
            &[],
            None,
            &translator,
            &cancel,
        )
        .take(Some((&mut Conversation::new(), &[])), &mock.clone().erase())
        .await?
        .context("a translation")?;
        assert_eq!(answer[0].text, "Argh!");
        let requests = mock.requests();
        let temperatures: Vec<_> = requests.iter().map(|asked| asked.temperature).collect();
        assert_eq!(temperatures, [None, Some(0.4)]);
        Ok(())
    }

    #[test]
    fn keys_sort_in_reading_order() {
        let mut sorted = keys(12);
        sorted.sort();
        assert_eq!(sorted, keys(12));
        assert_eq!(keys(12)[0], "01");
    }

    #[test]
    fn an_answer_must_hold_every_text_and_no_other() {
        let keys = keys(2);
        assert_eq!(
            answers(r#"{"1": " One ", "2": "Two"}"#, &keys).expect("an answer"),
            [" One ", "Two"].map(|s| TextAnswer::from(s.to_owned()))
        );
        assert!(answers(r#"{"1": "One"}"#, &keys).is_err());
        assert!(answers(r#"{"1": "One", "2": " "}"#, &keys).is_err());
        assert!(answers(r#"{"1": "One", "2": "Two", "3": "Three"}"#, &keys).is_err());
        assert!(answers("One, Two", &keys).is_err());
        let flagged = answers(
            r#"{"1":"One","2":{"translation":"Two","reason":"Ambiguous speaker"}}"#,
            &keys,
        )
        .unwrap();
        assert_eq!(flagged[1].reason.as_deref(), Some("Ambiguous speaker"));
        assert!(
            answers(
                r#"{"1":"One","2":{"translation":"Two","reason":" "}}"#,
                &keys
            )
            .is_err()
        );
        let fenced = indoc! {r#"
            ```json
            {"1": "One", "2": "Two"}
            ```"#
        };
        assert_eq!(
            answers(fenced, &keys).expect("an answer"),
            ["One", "Two"].map(|s| TextAnswer::from(s.to_owned()))
        );
    }
}
