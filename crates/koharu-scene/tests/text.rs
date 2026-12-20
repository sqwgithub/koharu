//! Texts, block translations, and attributes.

mod common;
use common::*;
use koharu_scene::{CharStyle, Content, Error, LayerId, Op, RichText, Session, Span, Text};
use serde_json::json;

fn text(session: &Session, layer: LayerId) -> Text {
    match &common::layer(session, layer).content {
        Content::Text(text) => (**text).clone(),
        Content::Block(block) => block.translation.clone().expect("a translation"),
        other => panic!("{other:?} holds no text"),
    }
}

fn set_text(session: &mut Session, layer: LayerId, text: &str) -> koharu_scene::Result<()> {
    session
        .apply(edit(vec![Op::SetText {
            layer: layer.into(),
            text: text.to_owned(),
        }]))
        .map(|_| ())
}

fn marked(text: &RichText) -> Vec<(&str, Option<u16>)> {
    text.0
        .iter()
        .map(|span| (span.insert.as_str(), span.attributes.weight))
        .collect()
}

#[test]
fn project_latin_orientation_updates_only_unlocked_vertical_lettering() -> koharu_scene::Result<()>
{
    let (_dir, mut session, first) = session();
    let second = page(&mut session);
    let vertical = json!({"kind":"text", "direction":"vertical", "content":"中文ABC"});
    let standalone = add(&mut session, first, None, vertical.clone());
    let block = add(
        &mut session,
        second,
        None,
        json!({"kind":"block",
            "source":{"direction":"horizontal"}, "translation":{"direction":"vertical","content":"字A"}
        }),
    );
    add(
        &mut session,
        first,
        None,
        json!({"kind":"block",
            "source":{"direction":"vertical"}, "translation":{"direction":"horizontal","content":"A"}
        }),
    );
    add(
        &mut session,
        first,
        None,
        json!({"kind":"block","source":{"direction":"vertical"}}),
    );
    add(
        &mut session,
        second,
        None,
        json!({"kind":"text","content":"横排ABC"}),
    );
    let group = add(&mut session, second, None, json!({"kind":"group"}));
    add(&mut session, second, Some(group), vertical);
    apply(
        &mut session,
        vec![json!({"op":"update_layer","layer":group,"patch":{"locked":true}})],
    )?;

    let original = session.project();
    session.apply(edit(vec![Op::SetVerticalLatinOrientation {
        upright: true,
    }]))?;
    let updated = session.project();
    session.undo()?;
    assert_eq!(session.project(), original);
    apply(
        &mut session,
        vec![
            json!({"op":"update_layer","layer":standalone,"patch":{"style":{"upright_latin":true}}}),
            json!({"op":"update_layer","layer":block,"patch":{"translation":{"style":{"upright_latin":true}}}}),
        ],
    )?;
    assert_eq!(session.project(), updated);
    session.apply(edit(vec![Op::SetVerticalLatinOrientation {
        upright: false,
    }]))?;
    assert_eq!(session.project(), original);
    Ok(())
}

#[test]
fn set_text_keeps_marks_on_the_characters_that_stayed() {
    let (_dir, mut session, page) = session();
    let layer = add(
        &mut session,
        page,
        None,
        json!({"kind": "text", "content": [
            {"insert": "Hello", "attributes": {"weight": 700}},
            {"insert": " world"},
        ]}),
    );
    set_text(&mut session, layer, "Hello there world").expect("a text");
    assert_eq!(
        marked(&text(&session, layer).content),
        [("Hello", Some(700)), (" there world", None)]
    );
    set_text(&mut session, layer, "Help world").expect("a text");
    assert_eq!(
        marked(&text(&session, layer).content),
        [("Hel", Some(700)), ("p world", None)]
    );

    // The rich editor's spans replace the text whole, joined as stored.
    session
        .apply(edit(vec![Op::SetRichText {
            layer: layer.into(),
            spans: vec![
                Span {
                    insert: "a".into(),
                    ..Span::default()
                },
                Span::default(),
                Span {
                    insert: "b".into(),
                    ..Span::default()
                },
            ],
        }]))
        .expect("spans");
    assert_eq!(marked(&text(&session, layer).content), [("ab", None)]);

    let raster = add(&mut session, page, None, json!({"kind": "raster"}));
    let error = set_text(&mut session, raster, "x").expect_err("a raster has no text");
    assert!(matches!(error, Error::Invalid { .. }), "{error}");
}

#[test]
fn typing_splices_and_marks_rich_text_keeping_the_other_characters_marks() {
    let bold = CharStyle {
        weight: Some(700),
        ..CharStyle::default()
    };
    let text = RichText(vec![
        Span {
            insert: "Hello".to_owned(),
            attributes: bold.clone(),
            ruby: None,
        },
        Span {
            insert: " world".to_owned(),
            ..Span::default()
        },
    ]);
    // A character typed at the bold word's end takes its marks.
    let typed = text.spliced(5..5, "!", &text.marks_at(5));
    assert_eq!(marked(&typed), [("Hello!", Some(700)), (" world", None)]);
    // Typing over a selection replaces it with the given marks.
    let over = text.spliced(3..8, "p wo", &CharStyle::default());
    assert_eq!(marked(&over), [("Hel", Some(700)), ("p world", None)]);
    // Marking a range splits its spans, and alike neighbours join again.
    let light = CharStyle {
        weight: Some(300),
        ..CharStyle::default()
    };
    let lightened = text.marked(3..8, &light);
    assert_eq!(
        marked(&lightened),
        [("Hel", Some(700)), ("lo wo", Some(300)), ("rld", None)]
    );
    assert_eq!(
        marked(&lightened.marked(3..5, &bold)),
        [("Hello", Some(700)), (" wo", Some(300)), ("rld", None)]
    );
    // At the start a character takes the first one's marks.
    assert_eq!(text.marks_at(0), bold);
    assert_eq!(text.marks_at(6), CharStyle::default());
    assert_eq!(RichText::default().marks_at(0), CharStyle::default());
}

/// Each span's characters and its ruby.
fn annotated(text: &RichText) -> Vec<(&str, Option<&str>)> {
    text.0
        .iter()
        .map(|span| (span.insert.as_str(), span.ruby.as_deref()))
        .collect()
}

#[test]
fn a_base_keeps_its_ruby_until_it_is_reworded() {
    let text = RichText::from("the Holy Sword rises").annotated(4..14, Some("Excalibur"));
    let ruby = Some("Excalibur");
    assert_eq!(
        annotated(&text),
        [("the ", None), ("Holy Sword", ruby), (" rises", None)]
    );
    // What's typed inside a base is part of it, and at its edges isn't.
    let plain = CharStyle::default();
    assert_eq!(
        text.spliced(8..8, "y", &plain).ruby(),
        [(4..15, "Excalibur")]
    );
    assert_eq!(
        text.spliced(4..4, "x", &plain).ruby(),
        [(5..15, "Excalibur")]
    );
    assert_eq!(
        text.spliced(14..14, "s", &plain).ruby(),
        [(4..14, "Excalibur")]
    );
    // Deleting from its middle leaves one base, and styling it two spans of one.
    assert_eq!(
        text.spliced(8..9, "", &plain).ruby(),
        [(4..13, "Excalibur")]
    );
    let bold = CharStyle {
        weight: Some(700),
        ..CharStyle::default()
    };
    let styled = text.marked(9..14, &bold);
    assert_eq!(styled.0.len(), 4);
    assert_eq!(styled.ruby(), [(4..14, "Excalibur")]);

    // A new wording keeps the ruby of a base it leaves alone or changes a part
    // of, its last letter too, and drops that of one it runs past or rewords.
    let replaced = |new: &str| text.replaced(new);
    assert_eq!(
        annotated(&replaced("and the Holy Swords rose")),
        [("and the ", None), ("Holy Sword", ruby), ("s rose", None)]
    );
    assert_eq!(
        annotated(&replaced("the Holy Sworn rises")),
        [("the ", None), ("Holy Sworn", ruby), (" rises", None)]
    );
    for new in [
        "the 8 rises",
        "the Holy Grail sets",
        "She left home yesterday.",
    ] {
        assert_eq!(annotated(&replaced(new)), [(new, None)]);
    }
    // Nor does a whole text's stay for the letters two wordings share.
    let whole = RichText::from("Holy Sword").annotated(0..10, Some("Excalibur"));
    assert_eq!(whole.replaced("High Steward").ruby(), []);
}

#[test]
fn ruby_is_never_over_the_white_space_at_its_base_s_ends() {
    let text = RichText::from(
        "you shall
 fall now",
    );
    assert_eq!(
        text.annotated(9..16, Some("ruby")).ruby(),
        [(11..15, "ruby")]
    );
    assert_eq!(text.annotated(9..11, Some("ruby")), text);
}

#[test]
fn a_ruby_on_part_of_a_base_takes_the_rest_s_off() {
    let text = RichText::from("東京都").annotated(0..9, Some("とうきょうと"));
    assert_eq!(
        annotated(&text.annotated(0..6, Some("とうきょう"))),
        [("東京", Some("とうきょう")), ("都", None)]
    );
    assert_eq!(annotated(&text.annotated(3..6, None)), [("東京都", None)]);
}

#[test]
fn text_and_duplicates_survive_reopening() {
    let (_dir, path) = path();
    let mut session = Session::create(&path, koharu_scene::Meta::default()).expect("a project");
    let page = page(&mut session);
    let balloon = add(
        &mut session,
        page,
        None,
        json!({"kind": "balloon", "outline": outline()}),
    );
    let block = add(&mut session, page, Some(balloon), block(0.0));
    set_text(&mut session, block, "Hi").expect("a translation");
    let change = session
        .apply(edit(vec![Op::DuplicateLayer {
            layer: balloon.into(),
            id: None,
            index: None,
        }]))
        .expect("a duplicate");
    let (copy, copied_block) = (created_layer(&change, 0), created_layer(&change, 1));
    assert_eq!(layer(&session, copy).name, layer(&session, balloon).name);
    assert_eq!(text(&session, copied_block).content.text(), "Hi");
    set_text(&mut session, copied_block, "Bye").expect("a translation");
    assert_eq!(
        text(&session, block).content.text(),
        "Hi",
        "the copy is its own"
    );

    let before = session.project();
    drop(session);
    let session = Session::open(&path, koharu_scene::Meta::default()).expect("it opens");
    assert_eq!(session.project(), before);
    assert_eq!(text(&session, copied_block).content.text(), "Bye");
}

#[test]
fn a_blocks_translation_comes_and_goes_with_its_own_ops() {
    let (_dir, mut session, page) = session();
    let block = add(&mut session, page, None, block(24.0));
    set_text(&mut session, block, "Hello").expect("a translation");
    // It starts in its source's place.
    let Content::Block(added) = &layer(&session, block).content else {
        panic!("not a block")
    };
    assert_eq!(
        added.translation,
        Some(Text {
            content: RichText::from("Hello"),
            ..added.source.clone()
        })
    );
    apply(
        &mut session,
        vec![json!({"op": "update_layer", "layer": block, "patch": {"translation": null}})],
    )
    .expect("no translation");
    let Content::Block(gone) = &layer(&session, block).content else {
        panic!("not a block")
    };
    assert_eq!(gone.translation, None);
    session.undo().expect("undo").expect("a step");
    assert_eq!(text(&session, block).content.text(), "Hello");

    let balloon = add(
        &mut session,
        page,
        None,
        json!({"kind": "balloon", "outline": outline()}),
    );
    let error = set_text(&mut session, balloon, "x").expect_err("a balloon has no text");
    assert!(matches!(error, Error::Invalid { .. }), "{error}");

    // Attributes: the last writer wins, and an empty namespace goes.
    let set = |value: serde_json::Value| json!({"op": "set_attribute", "layer": block, "namespace": "c2pa", "key": "ocr", "value": value});
    apply(&mut session, vec![set(json!({"action": "c2pa.created"}))]).expect("an attribute");
    apply(&mut session, vec![set(json!({"action": "c2pa.edited"}))]).expect("an attribute");
    assert_eq!(
        layer(&session, block).attributes["c2pa"]["ocr"],
        json!({"action": "c2pa.edited"})
    );
    apply(&mut session, vec![set(serde_json::Value::Null)]).expect("no attribute");
    assert!(layer(&session, block).attributes.is_empty());

    // A lock above stops text and attribute writes alike.
    apply(
        &mut session,
        vec![json!({"op": "update_layer", "layer": block, "patch": {"locked": true}})],
    )
    .expect("a lock");
    let error = set_text(&mut session, block, "x").expect_err("locked");
    assert!(matches!(error, Error::Locked { .. }), "{error}");
    let error = apply(&mut session, vec![set(json!(1))]).expect_err("locked");
    assert!(matches!(error, Error::Locked { .. }), "{error}");
    // Its mask can still be hidden.
    let hide = json!({"op": "update_layer", "layer": block, "patch": {"mask": {"visible": false}}});
    apply(&mut session, vec![hide]).expect("a hide");
}

#[test]
fn apply_candidate_preserves_marks_exclusions_and_undo() -> koharu_scene::Result<()> {
    use koharu_scene::{GlossaryEntry, GlossaryKind};
    let (_dir, mut session, page) = session();
    let source = "お兄さん";
    let add_line = |session: &mut Session, source: &str, translated: serde_json::Value| {
        add(
            session,
            page,
            None,
            json!({"kind":"block",
            "source":{"content": source}, "translation":{"content": translated}}),
        )
    };
    let changed = add_line(
        &mut session,
        "お兄さんだ",
        json!([
            {"insert":"是","attributes":{"weight":300}},
            {"insert":"哥","attributes":{"weight":700}},
            {"insert":"哥"},
            {"insert":"！","attributes":{"weight":400}},
        ]),
    );
    let excluded = add_line(&mut session, source, json!("哥哥"));
    let collision = add_line(&mut session, "お兄さんも弟も", json!("哥哥和弟弟"));
    let already = add_line(&mut session, source, json!("是大哥哥。"));
    let unknown = add_line(&mut session, source, json!("是家里的老大。"));
    let ambiguous = add_line(&mut session, "お兄さんです", json!("哥哥还是哥哥？"));
    let stale = add_line(&mut session, "娘", json!("哥哥"));
    let manual_name = add_line(&mut session, source, json!("原来是兄长。"));
    let exact = add_line(&mut session, source, json!("哥哥"));
    let hidden = add_line(&mut session, source, json!("哥哥"));
    let locked = add_line(&mut session, source, json!("哥哥"));
    let hidden_page = common::page(&mut session);
    let on_hidden_page = add(
        &mut session,
        hidden_page,
        None,
        json!({"kind":"block","source":{"content":source},"translation":{"content":"哥哥"}}),
    );
    apply(
        &mut session,
        vec![
            json!({"op":"update_layer","layer":hidden,"patch":{"visible":false}}),
            json!({"op":"update_layer","layer":locked,"patch":{"locked":true}}),
            json!({"op":"set_page_options","page":hidden_page,"excluded":true}),
        ],
    )?;
    let mut current = GlossaryEntry {
        source: source.into(),
        translation: "大哥哥".into(),
        kind: GlossaryKind::Term,
        note: String::new(),
        wiki_url: None,
        excluded_layers: [excluded].into(),
    };
    let old = GlossaryEntry {
        translation: "哥哥".into(),
        ..current.clone()
    };
    let other = GlossaryEntry {
        source: "弟".into(),
        ..old.clone()
    };
    let ops = session.project().analyzed_glossary(
        vec![vec![old.clone(), current.clone()]],
        vec![current.clone(), other.clone()],
        vec![],
        None,
    );
    session.apply(common::edit(ops))?;
    session.apply(common::edit(vec![Op::EditManualCandidate {
        source: source.into(),
        translation: "兄长".into(),
        remove: false,
    }]))?;
    let locations = [
        manual_name,
        exact,
        hidden,
        locked,
        on_hidden_page,
        changed,
        changed,
        excluded,
        collision,
        already,
        unknown,
        ambiguous,
        stale,
    ];
    use koharu_scene::CandidateDecision::{Located, Uncertain};
    let at = |full: &str, name: &str| {
        let start = full.find(name).unwrap();
        std::iter::once(start..start + name.len()).collect()
    };
    let plan = session
        .project()
        .candidate_plan(&current, &locations, &[])?;
    let decisions = [
        (changed, Located(at("是哥哥！", "哥哥"))),
        (collision, Located(at("哥哥和弟弟", "哥哥"))),
        (already, Located(at("是大哥哥。", "大哥哥"))),
        (unknown, Located(at("是家里的老大。", "老大"))),
        (
            ambiguous,
            Uncertain {
                reason: "two possible addresses".into(),
                spans: at("哥哥还是哥哥？", "哥哥"),
            },
        ),
        (manual_name, Located(at("原来是兄长。", "兄长"))),
    ]
    .into();
    let (ops, updated, reviews) = session.project().settle_candidate(&plan, &decisions, &[])?;
    assert_eq!((updated, reviews), (4, 2));
    session.apply(common::edit(ops))?;
    assert!(
        session
            .project()
            .settle_candidate(&plan, &decisions, &[])
            .is_err()
    );
    assert_eq!(text(&session, exact).content.text(), "大哥哥");
    assert_eq!(text(&session, hidden).content.text(), "哥哥");
    assert_eq!(text(&session, manual_name).content.text(), "原来是大哥哥。");
    assert_eq!(text(&session, unknown).content.text(), "是家里的大哥哥。");
    assert_eq!(text(&session, collision).content.text(), "哥哥和弟弟");
    assert_eq!(
        marked(&text(&session, changed).content),
        [("是", Some(300)), ("大哥哥", Some(700)), ("！", Some(400))]
    );
    let again = session
        .project()
        .candidate_plan(&current, &locations, &[])?;
    assert!(again.lines.is_empty());
    assert!(
        session
            .project()
            .settle_candidate(&again, &Default::default(), &[])?
            .0
            .is_empty()
    );
    let pending = session.project().candidate_reviews(&[])?;
    let selected = session.project().glossary().to_vec();
    session.apply(common::edit(vec![Op::ClearGlossary {
        project: session.id(),
    }]))?;
    session.apply(common::edit(vec![Op::SetGlossary {
        previous: vec![],
        entries: selected,
    }]))?;
    assert!(session.project().candidate_reviews(&[])?.is_empty());
    assert_eq!(text(&session, ambiguous).content.text(), "哥哥还是哥哥？");
    session.undo()?;
    session.undo()?;
    assert_eq!(session.project().candidate_reviews(&[])?, pending);
    let review = pending
        .iter()
        .find(|r| r.location.layer == ambiguous)
        .unwrap();
    assert_eq!(review.preview.as_deref(), Some("大哥哥还是哥哥？"));
    assert!(
        pending
            .iter()
            .find(|r| r.location.layer == collision)
            .unwrap()
            .preview
            .is_none()
    );
    let protected = GlossaryEntry {
        source: "です".into(),
        translation: "哥哥".into(),
        ..old.clone()
    };
    let changed_rules = [protected];
    let protected_review = session
        .project()
        .candidate_reviews(&changed_rules)?
        .into_iter()
        .find(|r| r.location.layer == ambiguous)
        .unwrap();
    assert!(protected_review.preview.is_none());
    assert!(
        session
            .project()
            .candidate_review_ops(review, review.preview.as_deref(), &changed_rules)
            .is_err()
    );
    apply(
        &mut session,
        vec![json!({"op":"update_layer","layer":ambiguous,"patch":{"visible":false}})],
    )?;
    assert_eq!(session.project().candidate_reviews(&[])?.len(), 1);
    assert!(
        session
            .project()
            .candidate_review_ops(review, Some("大哥哥"), &[])
            .is_err()
    );
    session.undo()?;
    let dismissed = session.project().candidate_review_ops(review, None, &[])?;
    session.apply(common::edit(dismissed))?;
    assert_eq!(text(&session, ambiguous).content.text(), "哥哥还是哥哥？");
    assert!(
        session
            .project()
            .candidate_plan(&current, &[ambiguous], &[])?
            .lines
            .is_empty()
    );
    assert_eq!(session.project().candidate_reviews(&[])?.len(), 1);
    session.undo()?;
    let resolve = session
        .project()
        .candidate_review_ops(review, Some("大哥哥，还是他？"), &[])?;
    session.apply(common::edit(resolve))?;
    assert_eq!(text(&session, ambiguous).content.text(), "大哥哥，还是他？");
    assert_eq!(session.project().candidate_reviews(&[])?.len(), 1);
    assert!(
        session
            .project()
            .candidate_plan(&current, &[ambiguous], &[])?
            .lines
            .is_empty()
    );
    assert!(
        session
            .project()
            .candidate_review_ops(review, None, &[])
            .is_err()
    );
    session.undo()?;
    assert_eq!(session.project().candidate_reviews(&[])?, pending);
    session.undo()?;
    assert_eq!(
        marked(&text(&session, changed).content),
        [
            ("是", Some(300)),
            ("哥", Some(700)),
            ("哥", None),
            ("！", Some(400))
        ]
    );
    let previous = session.project().glossary().to_vec();
    current.translation = old.translation;
    session.apply(common::edit(vec![Op::SetGlossary {
        previous,
        entries: vec![current.clone(), other],
    }]))?;
    let plan = session
        .project()
        .candidate_plan(&current, &[already], &[])?;
    let (ops, updated, _) = session.project().settle_candidate(
        &plan,
        &[(already, Located(at("是大哥哥。", "大哥哥")))].into(),
        &[],
    )?;
    assert_eq!(updated, 1);
    session.apply(common::edit(ops))?;
    assert_eq!(text(&session, already).content.text(), "是哥哥。");
    Ok(())
}
