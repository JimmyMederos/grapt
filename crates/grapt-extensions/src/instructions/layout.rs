//! How an instruction epoch arranges its request prefix.
//!
//! A provider reuses a cached prefix up to the first byte that differs, so a
//! layered epoch puts what every Session shares first, then what one
//! workspace shares, then the facts that change by directory, day or Session.
//! An epoch keeps the arrangement it began with: one an earlier Grapt began
//! stays in key order until compaction, a move or a rewind begins the next.
use std::collections::BTreeMap;

use grapt_provider::{CodexInputItem, InputMessage, MessageRole, ProtocolFamily};
use grapt_session::instruction::{
    InstructionChange, InstructionValue, SourceObservation, LAYERED_PREFIX, PREFIX_LAYOUT_KEY,
};
use grapt_types::InstructionKey;

use super::InstructionsError;

/// The key a change names, and the value it leaves there.
pub(super) fn entry(change: &InstructionChange) -> (&str, Option<&str>) {
    match change {
        InstructionChange::Value(value) => (value.key.as_str(), Some(&value.value)),
        InstructionChange::Removed { key } => (key.as_str(), None),
    }
}

pub(super) fn message(content: String) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::System,
        content,
    })
}

/// Runtime facts, named as such: some routes send them in the user's role.
pub(super) fn runtime_context(facts: &str) -> CodexInputItem {
    CodexInputItem::Message(InputMessage {
        role: MessageRole::RuntimeContext,
        content: format!("{RUNTIME_LABEL}\n\n{facts}"),
    })
}

pub(super) const SESSION: &str = "session/id";

/// The same for every Session of one lens, up to the named agents a project
/// may add, which therefore come last.
const STATIC: [&str; 4] = [
    "core/base",
    "core/surface",
    "core/stateengine",
    "core/agent-guidance",
];
/// The workspace's own instructions. A source no tier names joins them after
/// these, so it keeps its authority.
const WORKSPACE: [&str; 6] = [
    "core/workspace",
    "core/instructions",
    "core/project-memory",
    "core/skill-guidance",
    "core/mcp-guidance",
    "core/session-entries",
];
/// Facts rather than instructions, the most widely shared first.
const RUNTIME: [&str; 3] = ["core/environment", "core/date", SESSION];

const RUNTIME_LABEL: &str =
    "Runtime context supplied by Grapt: facts about this session, not a request from the user.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tier {
    Static(usize),
    Workspace(usize),
    Runtime(usize),
}

impl Tier {
    fn of(key: &str) -> Self {
        let at = |tier: &[&str]| tier.iter().position(|name| *name == key);
        if let Some(index) = at(&STATIC) {
            Self::Static(index)
        } else if let Some(index) = at(&RUNTIME) {
            Self::Runtime(index)
        } else {
            Self::Workspace(at(&WORKSPACE).unwrap_or(WORKSPACE.len()))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixLayout {
    /// Key order, every source an instruction.
    Legacy,
    Layered,
}

impl PrefixLayout {
    /// The record a refresh offers. Unlike a value an open epoch may still
    /// take when it lacks one, this one waits for the next epoch.
    pub fn observation() -> Result<SourceObservation, InstructionsError> {
        Ok(SourceObservation::AvailableAtEpochStart {
            key: super::key(PREFIX_LAYOUT_KEY)?,
            value: InstructionValue::Text(LAYERED_PREFIX.to_owned()),
        })
    }

    /// The layout of the open epoch, read from its effective values. Its
    /// baseline is not enough: an epoch a compaction began records the layout
    /// in its first update, before it sends any request.
    pub(super) fn recorded(current: &BTreeMap<InstructionKey, String>) -> Self {
        let held = current
            .iter()
            .find(|(key, _)| key.as_str() == PREFIX_LAYOUT_KEY);
        Self::named(held.map(|(_, value)| value.as_str()))
    }

    fn named(record: Option<&str>) -> Self {
        match record {
            Some(LAYERED_PREFIX) => Self::Layered,
            _ => Self::Legacy,
        }
    }

    /// The layout once `changes` are taken.
    pub(super) fn after(self, changes: &[InstructionChange]) -> Self {
        let mut records = changes.iter().map(entry);
        records
            .find(|(key, _)| *key == PREFIX_LAYOUT_KEY)
            .map_or(self, |(_, record)| Self::named(record))
    }

    /// Whether the source `key` is a runtime fact this layout keeps out of
    /// its instructions.
    pub(super) fn sends_apart(self, key: &str) -> bool {
        self == Self::Layered && Tier::of(key) >= Tier::Runtime(0)
    }

    /// Arrange `sources`, given in key order, as one System message each.
    /// `catalog`, the tool schemas a header lacks, is an instruction too.
    pub(super) fn arrange(
        self,
        mut sources: Vec<(&str, String)>,
        catalog: Option<CodexInputItem>,
    ) -> (Vec<CodexInputItem>, Marks) {
        let instructions = match self {
            Self::Legacy => sources.len(),
            Self::Layered => {
                // Stable, so sources of one rank stay in key order.
                sources.sort_by_key(|(key, _)| Tier::of(key));
                sources.partition_point(|(key, _)| Tier::of(key) < Tier::Runtime(0))
            }
        };
        let width = usize::from(catalog.is_some());
        let marks = Marks {
            session: sources
                .iter()
                .position(|(key, _)| *key == SESSION)
                .map(|at| at + if at < instructions { 0 } else { width }),
            runtime: (instructions < sources.len()).then_some(instructions + width),
        };
        let mut items: Vec<_> = sources.into_iter().map(|(_, text)| message(text)).collect();
        items.splice(instructions..instructions, catalog);
        (items, marks)
    }
}

/// Where the sources a protocol family sends apart stand in a prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Marks {
    pub(super) session: Option<usize>,
    /// Where a layered prefix's runtime facts begin; they run to its end.
    runtime: Option<usize>,
}

/// How one request carries the instruction prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrefixShape {
    /// Every source as its own instruction.
    Whole,
    /// Without the Session line, which Anthropic requests send uncached.
    WithoutSession,
    /// A layered prefix's runtime facts as one closing item without
    /// instruction authority; an older one as [`Self::Whole`].
    RuntimeContext,
}

impl PrefixShape {
    pub fn for_family(family: ProtocolFamily) -> Self {
        match family {
            ProtocolFamily::OpenAiResponses | ProtocolFamily::ChatGptCodex => Self::RuntimeContext,
            ProtocolFamily::AnthropicMessages | ProtocolFamily::VertexAnthropic => {
                Self::WithoutSession
            }
            ProtocolFamily::OpenAiCompatible
            | ProtocolFamily::WatsonxChat
            | ProtocolFamily::BedrockConverse
            | ProtocolFamily::GoogleGemini
            | ProtocolFamily::VertexGemini
            | ProtocolFamily::CohereChat => Self::Whole,
        }
    }

    /// What a prefix gains when it is first arranged in layers, for sizing:
    /// the runtime item's own framing, whose role also has every instruction
    /// beside it sized as `developer`. The other shapes only reorder.
    pub(super) fn layered_framing(self) -> Option<CodexInputItem> {
        (self == Self::RuntimeContext).then(|| runtime_context(""))
    }

    pub(super) fn project(self, items: &[CodexInputItem], marks: Marks) -> Vec<CodexInputItem> {
        match (self, marks.runtime) {
            (Self::RuntimeContext, Some(start)) => {
                let (instructions, facts) = items.split_at(start.min(items.len()));
                let facts: Vec<_> = (facts.iter())
                    .filter_map(|fact| match fact {
                        CodexInputItem::Message(fact) => Some(fact.content.as_str()),
                        _ => None,
                    })
                    .collect();
                let mut prefix = instructions.to_vec();
                prefix.push(runtime_context(&facts.join("\n\n")));
                prefix
            }
            (Self::RuntimeContext, None) | (Self::Whole, _) => items.to_vec(),
            (Self::WithoutSession, _) => items
                .iter()
                .enumerate()
                .filter(|(position, _)| Some(*position) != marks.session)
                .map(|(_, item)| item.clone())
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{epoch, PreparedInstructions};
    use super::*;
    use grapt_session::instruction::{
        InstructionChange, InstructionHistory, InstructionUpdate, ResolvedInstruction,
    };
    use grapt_types::{EventSeq, InstructionEpoch};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Every visible source, in the order a layered epoch sends them.
    const LAYERED: [&str; 14] = [
        "core/base",
        "core/surface",
        "core/stateengine",
        "core/agent-guidance",
        "core/workspace",
        "core/instructions",
        "core/project-memory",
        "core/skill-guidance",
        "core/mcp-guidance",
        "core/session-entries",
        "plugin/unknown",
        "core/environment",
        "core/date",
        SESSION,
    ];

    fn held(key: &str, value: &str) -> Result<ResolvedInstruction, InstructionsError> {
        Ok(ResolvedInstruction {
            key: super::super::key(key)?,
            value: value.to_owned(),
        })
    }

    fn value(key: &str, value: &str) -> Result<InstructionChange, InstructionsError> {
        Ok(InstructionChange::Value(held(key, value)?))
    }

    /// Each source holding its own name, with the records beside them.
    fn baseline(layout: Option<&str>) -> Result<Vec<ResolvedInstruction>, InstructionsError> {
        let mut initial = LAYERED
            .iter()
            .map(|key| held(key, key))
            .collect::<Result<Vec<_>, _>>()?;
        initial.push(held("core/tool-lens", "openai@1+sh")?);
        initial.push(held("core/builtin-tool-epoch", "2")?);
        if let Some(layout) = layout {
            initial.push(held(PREFIX_LAYOUT_KEY, layout)?);
        }
        initial.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(initial)
    }

    /// An epoch begun on [`baseline`], then one update's `changes`, and what
    /// the epoch holds back.
    fn epoch_of(
        layout: Option<&str>,
        changes: Vec<InstructionChange>,
        held_back: &[InstructionChange],
    ) -> Result<PreparedInstructions, InstructionsError> {
        epoch_on(baseline(layout)?, changes, held_back)
    }

    fn epoch_on(
        initial: Vec<ResolvedInstruction>,
        changes: Vec<InstructionChange>,
        held_back: &[InstructionChange],
    ) -> Result<PreparedInstructions, InstructionsError> {
        let update = InstructionUpdate {
            seq: EventSeq::new(9),
            changes,
        };
        let history = InstructionHistory {
            epoch: InstructionEpoch::FIRST,
            through: EventSeq::FIRST,
            initial,
            updates: vec![update],
            skipped: Vec::new(),
        };
        epoch::prepare(history, [None, None, None], held_back)
    }

    fn prepared(
        baseline_layout: Option<&str>,
        update: Option<&str>,
    ) -> Result<PreparedInstructions, InstructionsError> {
        let layout = update.map(|layout| value(PREFIX_LAYOUT_KEY, layout));
        epoch_of(
            baseline_layout,
            layout.into_iter().collect::<Result<_, _>>()?,
            &[],
        )
    }

    /// The role and text of each item, in order.
    fn sent(items: &[CodexInputItem]) -> Vec<(MessageRole, &str)> {
        (items.iter())
            .filter_map(|item| match item {
                CodexInputItem::Message(message) => Some((message.role, message.content.as_str())),
                _ => None,
            })
            .collect()
    }

    /// The name each System item of `prefix` ends with.
    fn sources(prefix: &[CodexInputItem]) -> Vec<&str> {
        prefix
            .iter()
            .filter_map(|item| match item {
                CodexInputItem::Message(message) if message.role == MessageRole::System => {
                    message.content.lines().last()
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_layered_epoch_sends_static_then_workspace_then_runtime_sources() -> TestResult {
        let prepared = prepared(Some(LAYERED_PREFIX), None)?;
        for epochs in [true, false] {
            let whole = prepared.prefix(epochs, PrefixShape::Whole);
            assert_eq!(sources(&whole), LAYERED);
            let anthropic = prepared.prefix(epochs, PrefixShape::WithoutSession);
            assert_eq!(sources(&anthropic), LAYERED[..13]);
            let responses = prepared.prefix(epochs, PrefixShape::RuntimeContext);
            assert_eq!(sources(&responses), LAYERED[..11]);
            assert_eq!(responses[..11], whole[..11]);
            let [CodexInputItem::Message(runtime)] = &responses[11..] else {
                return Err("the runtime facts are not one closing item".into());
            };
            assert_eq!(runtime.role, MessageRole::RuntimeContext);
            let at = |needle: &str| runtime.content.find(needle);
            assert!(at(RUNTIME_LABEL) == Some(0) && at("core/environment") < at("core/date"));
            assert!(at("core/date") < at(SESSION), "{}", runtime.content);
        }
        assert_eq!(prepared.session_context(), Some(SESSION));
        Ok(())
    }

    #[test]
    fn a_catalog_update_stays_an_instruction_ahead_of_the_runtime_facts() {
        let named = |key: &'static str| (key, key.to_owned());
        let sources = vec![named("core/base"), named("core/date"), named(SESSION)];
        for (layout, order, session) in [
            (
                PrefixLayout::Legacy,
                ["core/base", "core/date", SESSION, "catalog"],
                2,
            ),
            (
                PrefixLayout::Layered,
                ["core/base", "catalog", "core/date", SESSION],
                3,
            ),
        ] {
            let (items, marks) = layout.arrange(sources.clone(), Some(message("catalog".into())));
            assert_eq!(self::sources(&items), order);
            assert_eq!(marks.session, Some(session));
        }
    }

    /// An epoch without the record, or with one this Grapt does not know,
    /// keeps key order and System items on every route.
    #[test]
    fn an_epoch_begun_before_the_record_keeps_key_order() -> TestResult {
        let mut key_order = LAYERED;
        key_order.sort_unstable();
        for recorded in [None, Some("1")] {
            let prepared = prepared(recorded, None)?;
            for epochs in [true, false] {
                let whole = prepared.prefix(epochs, PrefixShape::Whole);
                assert_eq!(sources(&whole), key_order);
                assert_eq!(prepared.prefix(epochs, PrefixShape::RuntimeContext), whole);
            }
        }
        Ok(())
    }

    /// A compaction promotes the old baseline, and the refresh that begins the
    /// next epoch records the layout as its first update, which says nothing
    /// to the model.
    #[test]
    fn the_epoch_after_an_older_one_is_layered_from_its_first_request() -> TestResult {
        let prepared = prepared(None, Some(LAYERED_PREFIX))?;
        let prefix = prepared.prefix(true, PrefixShape::Whole);
        assert_eq!(sources(&prefix), LAYERED);
        assert!(prepared.updates.is_empty());
        Ok(())
    }

    /// A new date or directory is no instruction, so a layered epoch sends it
    /// apart, after any instruction the same update changed.
    #[test]
    fn a_layered_epoch_sends_changed_runtime_facts_apart_from_instructions() -> TestResult {
        use MessageRole::{RuntimeContext, System};
        let date = || value("core/date", "tomorrow");
        let rules = || value("core/instructions", "new rules");
        let gone = InstructionChange::Removed {
            key: super::super::key("core/environment")?,
        };
        for (changes, instructions, facts) in [
            (
                vec![date()?, gone.clone()],
                vec![],
                vec!["tomorrow", "core/environment was removed"],
            ),
            (vec![rules()?], vec!["new rules"], vec![]),
            (
                vec![date()?, gone, rules()?],
                vec!["new rules"],
                vec!["tomorrow", "core/environment was removed"],
            ),
        ] {
            let layered = epoch_of(Some(LAYERED_PREFIX), changes.clone(), &[])?.update_items();
            assert!(layered.iter().all(|(seq, _)| *seq == EventSeq::new(9)));
            let layered: Vec<_> = layered.into_iter().map(|(_, item)| item).collect();
            let expected: Vec<_> = [(System, &instructions), (RuntimeContext, &facts)]
                .into_iter()
                .filter(|(_, texts)| !texts.is_empty())
                .collect();
            let layered = sent(&layered);
            assert_eq!(layered.len(), expected.len(), "{layered:?}");
            for ((role, text), (as_role, texts)) in layered.iter().zip(expected) {
                assert_eq!(*role, as_role);
                assert_eq!(text.starts_with(RUNTIME_LABEL), as_role == RuntimeContext);
                assert!(texts.iter().all(|own| text.contains(own)), "{text}");
            }
            // An older epoch keeps the one System item it already sent.
            let older = epoch_of(None, changes, &[])?.update_items();
            let [(_, older)] = older.as_slice() else {
                return Err("an older epoch split its update".into());
            };
            let older = sent(std::slice::from_ref(older));
            let every = instructions.iter().chain(&facts);
            assert!(older[0].0 == System && !older[0].1.contains(RUNTIME_LABEL));
            assert!(
                every.clone().all(|own| older[0].1.contains(own)),
                "{older:?}"
            );
        }
        Ok(())
    }

    /// The first layered epoch of an older Session is sized with the framing
    /// its prefix gains, though the record itself is never shown.
    #[test]
    fn the_first_layered_epoch_is_sized_with_its_framing() -> TestResult {
        use PrefixShape::{RuntimeContext, Whole, WithoutSession};
        let held_back = [value(PREFIX_LAYOUT_KEY, LAYERED_PREFIX)?];
        for epochs in [true, false] {
            let older = epoch_of(None, Vec::new(), &held_back)?;
            let (update, growth) = older.next_epoch(epochs, RuntimeContext);
            assert!(update.is_empty(), "{update:?}");
            let growth = sent(&growth);
            assert!(
                matches!(growth[..], [(MessageRole::RuntimeContext, text)]
                    if text.starts_with(RUNTIME_LABEL)),
                "{growth:?}"
            );
            for shape in [Whole, WithoutSession] {
                assert_eq!(older.next_epoch(epochs, shape), (&[][..], Vec::new()));
            }
            let layered = epoch_of(Some(LAYERED_PREFIX), Vec::new(), &held_back)?;
            assert_eq!(layered.next_epoch(epochs, RuntimeContext).1, []);
        }
        // What the new epoch takes beside the record is rendered as it sends it.
        let held_back = [held_back[0].clone(), value("core/date", "tomorrow")?];
        let older = epoch_of(None, Vec::new(), &held_back)?;
        let (update, _) = older.next_epoch(true, RuntimeContext);
        assert!(matches!(
            sent(update)[..],
            [(MessageRole::RuntimeContext, _)]
        ));
        Ok(())
    }

    /// What a compaction is sized with is what the epoch it begins sends, item
    /// for item: the values the open epoch replaced, and those it holds back.
    #[test]
    fn the_next_prefix_is_what_the_next_epoch_sends() -> TestResult {
        use PrefixShape::{RuntimeContext, Whole, WithoutSession};
        let record = || value(PREFIX_LAYOUT_KEY, LAYERED_PREFIX);
        let gone = |key| {
            Ok::<_, InstructionsError>(InstructionChange::Removed {
                key: super::super::key(key)?,
            })
        };
        for (layout, held_back) in [
            (None, vec![record()?]),
            (
                None,
                vec![
                    record()?,
                    value("core/base", "new base")?,
                    value("core/date", "tomorrow")?,
                ],
            ),
            (
                None,
                vec![record()?, gone("core/environment")?, gone("core/surface")?],
            ),
            (Some(LAYERED_PREFIX), vec![]),
            (Some(LAYERED_PREFIX), vec![value("core/date", "tomorrow")?]),
        ] {
            for replaced in [None, Some("new rules")] {
                let changes = replaced.map(|rules| value("core/instructions", rules));
                let changes: Vec<_> = changes.into_iter().collect::<Result<_, _>>()?;
                let open = epoch_of(layout, changes, &held_back)?;
                let mut promoted = baseline(layout)?;
                for held in &mut promoted {
                    if let Some(rules) =
                        replaced.filter(|_| held.key.as_str() == "core/instructions")
                    {
                        held.value = rules.to_owned();
                    }
                }
                let next = epoch_on(promoted, held_back.clone(), &[])?;
                let update: Vec<_> = next
                    .update_items()
                    .into_iter()
                    .map(|(_, item)| item)
                    .collect();
                for shape in [RuntimeContext, Whole, WithoutSession] {
                    for epochs in [true, false] {
                        assert_eq!(open.next_prefix(epochs, shape), next.prefix(epochs, shape));
                        let expected = if epochs { &update[..] } else { &[] };
                        assert_eq!(open.next_epoch(epochs, shape).0, expected);
                    }
                }
            }
        }
        Ok(())
    }
}
