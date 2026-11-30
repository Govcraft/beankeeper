//! Keep a tool description from naming tools its connection cannot call.
//!
//! A description routes an agent to neighboring tools: the one to use instead,
//! or the one that corrects a change. A connection lists only the tools its
//! grant allows, so a sentence naming a tool missing from that list would send
//! the agent to a call that can only be refused.

use rmcp::model::Tool;
use std::{collections::HashSet, sync::LazyLock};

use crate::operation::{Exposure, Operation};

/// Every ledger tool name, whatever a connection is allowed to list.
static LEDGER_TOOLS: LazyLock<HashSet<&'static str>> = LazyLock::new(|| {
    Operation::ALL
        .iter()
        .filter_map(|operation| match operation.exposure() {
            Exposure::Both(tool) | Exposure::McpOnly(tool, _) => Some(tool),
            Exposure::Grouped(_) | Exposure::CliOnly(_) => None,
        })
        .collect()
});

/// Drop, from each listed tool's description, the sentences that name a
/// ledger tool the list does not offer.
///
/// A list that offers every ledger tool is left untouched. Every list this
/// crate publishes is already filtered; a host that narrows a list, such as
/// one from `LedgerAccess::tools`, filters the list it publishes again.
pub fn publish(tools: &mut [Tool]) {
    let listed: HashSet<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
    if LEDGER_TOOLS.iter().all(|tool| listed.contains(*tool)) {
        return;
    }
    let callable = |word: &str| listed.contains(word) || !LEDGER_TOOLS.contains(word);
    for tool in tools {
        let Some(description) = tool.description.as_deref() else {
            continue;
        };
        let kept = callable_sentences(description, callable);
        if kept.len() != description.len() {
            tool.description = Some(kept.into());
        }
    }
}

/// The first sentence of `description`, then each later sentence whose every
/// word is `callable`.
///
/// A sentence ends at a full stop followed by a space. The first sentence says
/// what the tool does, so it is always kept.
fn callable_sentences(description: &str, callable: impl Fn(&str) -> bool) -> String {
    description
        .split_inclusive(". ")
        .enumerate()
        .filter(|(position, sentence)| *position == 0 || words(sentence).all(&callable))
        .map(|(_, sentence)| sentence)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// The identifier-shaped words of `text`: letters, digits and underscores.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
        .filter(|word| !word.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::LedgerAccess;

    fn reads(tool: &Tool) -> bool {
        tool.annotations
            .as_ref()
            .and_then(|annotations| annotations.read_only_hint)
            == Some(true)
    }

    fn described(tools: &[Tool]) -> Vec<(String, String)> {
        tools
            .iter()
            .map(|tool| {
                (
                    tool.name.to_string(),
                    tool.description.as_deref().unwrap_or_default().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn a_sentence_naming_an_uncallable_tool_is_dropped_and_the_rest_kept() {
        let description = "Freeze a draft claim. A reviewer then calls claim_approve. \
                           Pass the revision from claim_show.";
        assert_eq!(
            callable_sentences(description, |word| word != "claim_approve"),
            "Freeze a draft claim. Pass the revision from claim_show."
        );
        assert_eq!(
            callable_sentences(description, |word| word != "claim_show"),
            "Freeze a draft claim. A reviewer then calls claim_approve."
        );
        assert_eq!(callable_sentences(description, |_| true), description);
    }

    #[test]
    fn the_first_sentence_is_kept_whatever_it_names() {
        assert_eq!(
            callable_sentences(
                "Undo what claim_approve did. Then call claim_approve.",
                |_| false
            ),
            "Undo what claim_approve did."
        );
    }

    #[test]
    fn a_tool_name_inside_a_longer_identifier_is_not_a_mention() {
        let description = "Post it. The key txn_post_reference is yours.";
        assert_eq!(
            callable_sentences(description, |word| word != "txn_post"),
            description
        );
    }

    #[test]
    fn a_list_offering_every_ledger_tool_keeps_every_description() {
        let mut tools = LedgerAccess::ReadWrite.tools();
        let before = described(&tools);
        publish(&mut tools);
        assert_eq!(described(&tools), before);
    }

    #[test]
    fn a_narrower_list_names_only_the_tools_it_offers() {
        let full = described(&LedgerAccess::ReadWrite.tools());
        let mut tools = LedgerAccess::ReadWrite.tools();
        tools.retain(reads);
        publish(&mut tools);
        let listed: HashSet<String> = tools.iter().map(|tool| tool.name.to_string()).collect();
        let mut shortened = 0;
        for (name, description) in described(&tools) {
            for word in words(&description) {
                assert!(
                    listed.contains(word) || !LEDGER_TOOLS.contains(word),
                    "{name} names {word}, which this list does not offer: {description}"
                );
            }
            shortened += usize::from(!full.contains(&(name, description)));
        }
        assert!(
            shortened > 0,
            "no read tool routes to a tool that changes the books"
        );
    }

    /// The first sentence is kept on every connection, so the only other tools
    /// it may name are ones that read: a tool that changes the books is listed
    /// for fewer connections than the tool describing it.
    #[test]
    fn the_first_sentence_of_every_description_names_no_other_changing_tool() {
        let tools = LedgerAccess::ReadWrite.tools();
        let reads: HashSet<&str> = tools
            .iter()
            .filter(|tool| reads(tool))
            .map(|tool| tool.name.as_ref())
            .collect();
        let mut naming = Vec::new();
        for (name, description) in described(&tools) {
            let first = description.split_inclusive(". ").next().unwrap_or_default();
            for word in words(first) {
                if word != name && LEDGER_TOOLS.contains(word) && !reads.contains(word) {
                    naming.push(format!("{name} names {word}: {first}"));
                }
            }
        }
        assert!(naming.is_empty(), "{naming:#?}");
    }

    /// A full stop inside a sentence would split it in two and let half of it
    /// be dropped.
    #[test]
    fn no_description_abbreviates_with_a_full_stop() {
        for (name, description) in described(&LedgerAccess::ReadWrite.tools()) {
            for abbreviation in ["e.g. ", "i.e. ", "etc. ", "vs. ", "approx. ", "incl. "] {
                assert!(!description.contains(abbreviation), "{name}: {description}");
            }
        }
    }
}
