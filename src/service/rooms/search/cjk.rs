//! Search tokens for scripts that do not reliably separate words with spaces.

use std::{collections::HashSet, iter::from_fn};

use ruma::events::TimelineEventType;
use tuwunel_core::itertools::Either::{Left, Right};
use tuwunel_matrix::Event;

use super::WORD_MAX_LEN;
use crate::rooms::{state_accessor::plain_text_topic, timeline::ExtractBody};

pub(crate) fn is_cjk(c: char) -> bool {
	// Han and Kana, including marks; see mindroom-chat/src/app/lib/regex.ts.
	matches!(u32::from(c),
		0x3005..=0x3007 | 0x3021..=0x3029 | 0x3031..=0x3035 | 0x3038..=0x303C |
		0x3041..=0x3096 | 0x309D..=0x309F | 0x30A1..=0x30FA | 0x30FC..=0x30FF |
		0x31F0..=0x31FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF |
		0xFF66..=0xFF9F | 0x1AFF0..=0x1B16F | 0x20000..=0x3FFFF
	)
}

/// Nonempty token runs, split at punctuation and at changes of script class.
pub(super) fn segments(text: &str) -> impl Iterator<Item = (&str, bool)> {
	let mut chars = text.char_indices().peekable();
	from_fn(move || {
		let (start, first) = chars.find(|&(_, c)| is_cjk(c) || c.is_alphanumeric())?;
		let cjk = is_cjk(first);
		while chars
			.next_if(|&(_, c)| {
				if cjk {
					is_cjk(c)
				} else {
					!is_cjk(c) && c.is_alphanumeric()
				}
			})
			.is_some()
		{}
		let end = chars.peek().map_or(text.len(), |&(end, _)| end);
		text.get(start..end).map(|seg| (seg, cjk))
	})
}

/// CJK unigrams and bigrams, plus lowercase words of other scripts.
pub(crate) fn index_tokens(text: &str) -> impl Iterator<Item = String> + Send + '_ {
	tokens(text, true)
}

/// CJK bigrams (unigrams only for single-character runs), plus lowercase words.
pub(super) fn query_tokens(text: &str) -> impl Iterator<Item = String> + Send + '_ {
	tokens(text, false)
}

fn tokens(text: &str, index: bool) -> impl Iterator<Item = String> + Send + '_ {
	let mut seen = HashSet::new();
	segments(text)
		.flat_map(move |(seg, cjk)| {
			if !cjk {
				return Right(
					(seg.len() <= WORD_MAX_LEN)
						.then(|| seg.to_lowercase())
						.into_iter(),
				);
			}

			let chars = seg.char_indices();
			let unigrams = index || chars.clone().nth(1).is_none();
			Left(chars.flat_map(move |(start, c)| {
				let tail = seg.get(start..).expect("character boundary");
				let (first, rest) = tail.split_at(c.len_utf8());
				let unigram = unigrams.then(|| first.to_owned());
				let bigram = rest
					.chars()
					.next()
					.and_then(|next| {
						let len = first.len().saturating_add(next.len_utf8());
						tail.get(..len)
					})
					.map(str::to_owned);
				unigram.into_iter().chain(bigram)
			}))
		})
		.filter(move |word| seen.insert(word.clone()))
}

/// Runs whose bigrams alone do not establish a contiguous match.
pub(super) fn verify_runs(text: &str) -> impl Iterator<Item = &str> {
	segments(text)
		.filter(|&(seg, cjk)| cjk && seg.chars().nth(2).is_some())
		.map(|(seg, _)| seg)
}

/// Whole query segments for clients to highlight, not overlapping bigrams.
#[must_use]
pub fn highlight_terms(text: &str) -> Vec<String> {
	segments(text)
		.map(|(seg, _)| seg.to_lowercase())
		.collect()
}

/// The same text that timeline appends index for messages and topics.
pub(crate) fn searchable_text<E: Event>(pdu: &E) -> Option<String> {
	match *pdu.kind() {
		| TimelineEventType::RoomMessage => pdu.get_content::<ExtractBody>().ok()?.body,
		| TimelineEventType::RoomTopic => pdu.get_content().ok().and_then(plain_text_topic),
		| _ => None,
	}
}
