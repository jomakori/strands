//! Builds the one prompt sent to the LLM from a tag's strands and the chosen
//! guide (ticket T7; strand isolation fix STRD-79).
//!
//! A tag can hold several independent strands (threads) — a WhatsApp chat, a
//! Google Photos import, a manual note thread, and so on. Each strand keeps
//! its own notes in its own clearly separated section here, and the
//! instruction tells the model to summarize every strand from only its own
//! content, one brief item per strand. Nothing here merges notes across
//! strands or groups imports by source or time — that was the bug.

use strands_api_types::SummaryGuide;

/// One strand's worth of input to summarization: its thread title, if it has
/// one, and only that strand's own note bodies, oldest first. Notes with no
/// thread at all are handled by giving each one its own single-note strand
/// (see `store::group_by_strand`), so they never get merged with each other
/// either.
pub struct StrandNotes {
    pub title: Option<String>,
    pub bodies: Vec<String>,
}

/// Compose the prompt for `guide` over `strands` (a tag's notes, grouped by
/// strand, oldest strand first). Each preset carries its own instruction
/// line; a freeform guide uses the caller's own instructions verbatim
/// instead of one of ours.
pub fn build_prompt(guide: &SummaryGuide, strands: &[StrandNotes]) -> String {
    let instruction = match guide {
        SummaryGuide::Shorter => "Summarize the notes below as concisely as possible.",
        SummaryGuide::Takeaways => {
            "Summarize the notes below as a short bulleted list of key takeaways."
        }
        SummaryGuide::Detail => {
            "Summarize the notes below with as much relevant detail as possible."
        }
        SummaryGuide::Dates => {
            "Summarize the notes below, calling out every date and chronological detail."
        }
        SummaryGuide::Freeform { text } => text.as_str(),
    };

    let mut prompt = String::from(instruction);
    prompt.push_str(
        "\n\nThe notes below are grouped into strands, each marked with its own \
         \"Strand\" heading. Every strand is independent: summarize each strand using \
         only that strand's own notes, as one brief item per strand. Never merge, \
         compare, or group notes across different strands, and never group strands \
         together by source or time. If a strand has no content, say there is nothing \
         to summarize for it rather than inventing any.\n",
    );

    if strands.is_empty() {
        prompt.push_str("\n(no notes yet)");
        return prompt;
    }

    for (index, strand) in strands.iter().enumerate() {
        prompt.push_str("\n---\nStrand ");
        prompt.push_str(&(index + 1).to_string());
        if let Some(title) = strand.title.as_deref().filter(|title| !title.is_empty()) {
            prompt.push_str(": ");
            prompt.push_str(title);
        }
        prompt.push('\n');

        let mut wrote_body = false;
        for body in &strand.bodies {
            let body = body.trim();
            if body.is_empty() {
                continue;
            }
            prompt.push_str("- ");
            prompt.push_str(body);
            prompt.push('\n');
            wrote_body = true;
        }
        if !wrote_body {
            prompt.push_str("(no content)\n");
        }
    }

    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strand(title: Option<&str>, bodies: &[&str]) -> StrandNotes {
        StrandNotes {
            title: title.map(str::to_owned),
            bodies: bodies.iter().map(|body| (*body).to_owned()).collect(),
        }
    }

    #[test]
    fn each_preset_carries_its_own_instruction() {
        let strands = vec![strand(None, &["a"])];
        assert!(build_prompt(&SummaryGuide::Shorter, &strands).contains("concisely"));
        assert!(build_prompt(&SummaryGuide::Takeaways, &strands).contains("takeaways"));
        assert!(build_prompt(&SummaryGuide::Detail, &strands).contains("detail"));
        assert!(build_prompt(&SummaryGuide::Dates, &strands).contains("date"));
    }

    #[test]
    fn freeform_uses_the_callers_text_verbatim() {
        let prompt = build_prompt(
            &SummaryGuide::Freeform {
                text: "focus on dates and places".to_owned(),
            },
            &[strand(None, &["a"])],
        );
        assert!(prompt.starts_with("focus on dates and places"));
    }

    #[test]
    fn every_note_appears_in_the_prompt() {
        let strands = vec![strand(Some("Trip"), &["first note", "second note"])];
        let prompt = build_prompt(&SummaryGuide::Shorter, &strands);
        assert!(prompt.contains("first note"));
        assert!(prompt.contains("second note"));
    }

    #[test]
    fn no_strands_says_so_rather_than_an_empty_section() {
        let prompt = build_prompt(&SummaryGuide::Shorter, &[]);
        assert!(prompt.contains("no notes yet"));
    }

    #[test]
    fn instructs_the_model_to_keep_strands_independent() {
        let prompt = build_prompt(&SummaryGuide::Shorter, &[strand(None, &["a"])]);
        let lower = prompt.to_lowercase();
        assert!(lower.contains("independent"));
        assert!(lower.contains("never merge"));
    }

    /// The core STRD-79 regression: two strands must render as clearly
    /// separated sections, and one strand's content must never leak into
    /// another strand's section.
    #[test]
    fn each_strand_gets_its_own_section_with_no_cross_strand_leakage() {
        let strands = vec![
            strand(Some("WhatsApp with Mo"), &["lunch at noon"]),
            strand(
                Some("Google Photos: Paris trip"),
                &["photo from the Louvre"],
            ),
        ];
        let prompt = build_prompt(&SummaryGuide::Shorter, &strands);
        assert!(prompt.contains("Strand 1: WhatsApp with Mo"));
        assert!(prompt.contains("Strand 2: Google Photos: Paris trip"));

        let first_idx = prompt.find("Strand 1").expect("strand 1 heading");
        let second_idx = prompt.find("Strand 2").expect("strand 2 heading");
        let first_section = &prompt[first_idx..second_idx];
        let second_section = &prompt[second_idx..];

        assert!(first_section.contains("lunch at noon"));
        assert!(!first_section.contains("Louvre"));
        assert!(second_section.contains("Louvre"));
        assert!(!second_section.contains("lunch at noon"));
    }

    #[test]
    fn three_strands_stay_in_their_own_sections() {
        let strands = vec![
            strand(Some("A"), &["alpha content"]),
            strand(Some("B"), &["beta content"]),
            strand(Some("C"), &["gamma content"]),
        ];
        let prompt = build_prompt(&SummaryGuide::Takeaways, &strands);
        let a = prompt.find("Strand 1").unwrap();
        let b = prompt.find("Strand 2").unwrap();
        let c = prompt.find("Strand 3").unwrap();
        assert!(prompt[a..b].contains("alpha content") && !prompt[a..b].contains("beta"));
        assert!(prompt[b..c].contains("beta content") && !prompt[b..c].contains("gamma"));
        assert!(prompt[c..].contains("gamma content") && !prompt[c..].contains("alpha"));
    }

    #[test]
    fn an_empty_strand_says_so_instead_of_fabricating_content() {
        let strands = vec![strand(Some("Empty strand"), &["", "   "])];
        let prompt = build_prompt(&SummaryGuide::Shorter, &strands);
        assert!(prompt.contains("(no content)"));
        assert!(!prompt.contains("Empty strand content"));
    }

    #[test]
    fn blank_notes_in_an_otherwise_nonempty_strand_are_dropped_not_fabricated() {
        let strands = vec![strand(Some("Mixed"), &["", "real note", "  "])];
        let prompt = build_prompt(&SummaryGuide::Shorter, &strands);
        assert!(prompt.contains("- real note"));
        assert!(!prompt.contains("(no content)"));
    }
}
