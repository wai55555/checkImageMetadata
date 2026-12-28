//! Vorbis comment（`KEY=VALUE` 列）の解釈。FLAC / Ogg（Opus・Vorbis）共用（仕様書 §6.4.3）。
//!
//! ブロックのレイアウトは「vendor 長 u32 LE＋vendor 文字列＋エントリ数 u32 LE＋
//! （エントリ長 u32 LE＋`KEY=VALUE` バイト列）…」。各エントリは最初の `=` で分割し、
//! キーの照合は大文字小文字を区別しない（`PROMPT` = `prompt`）。ただし不問なのは
//! ラベル付けの照合だけで、大文字小文字だけが違うタグ同士を畳むことはしない。
//!
//! vendor 文字列はエンコーダ同定情報そのものなので捨てず、ラベル `vendor` の
//! 付随レコードとして返す。

use std::borrow::Cow;

use crate::av_keys;
use crate::extract::ScanIncompleteReason;
use crate::record::{DetailTokens, RecordView, Source};

/// メタデータブロック1個の上限。§6.4.0。
pub(crate) const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// ブロックあたりのタグ件数上限。§6.4.0。
pub(crate) const MAX_TAGS_PER_BLOCK: usize = 4096;
/// 単一タグ値の上限。§6.4.0。
pub(crate) const MAX_VALUE_BYTES: usize = 64 * 1024 * 1024;

/// `=` を持たないエントリのラベル。キーが無いためキー名由来のラベルを付けない。
pub(crate) const KEYLESS_LABEL: &str = "vorbis-comment";

/// Vorbis comment の解釈結果。
pub(crate) struct CommentScan {
    pub records: Vec<RecordView<'static>>,
    pub incomplete: Option<ScanIncompleteReason>,
}

/// Vorbis comment ブロックを解釈する。
///
/// `prefix_tokens` は呼び出し側が付ける由来トークン（Ogg の `stream=<連番>` 等）で、
/// 各レコードの `detail` の先頭（フォールバック印の次）に入る。
/// `fallback_unproven` は復旧・フォールバック経路で見つけたブロックかどうか。
pub(crate) fn parse(
    payload: &[u8],
    source: Source,
    prefix_tokens: &[String],
    fallback_unproven: bool,
) -> CommentScan {
    let context = Context {
        source,
        prefix_tokens,
        fallback_unproven,
    };
    let mut scan = CommentScan {
        records: Vec::new(),
        incomplete: None,
    };
    if payload.len() > MAX_BLOCK_BYTES {
        // ブロック上限超過。このブロックだけをスキップする。
        scan.mark(ScanIncompleteReason::LimitReached);
        return scan;
    }

    let Some((vendor, mut cursor)) = read_string(payload, 0) else {
        scan.mark(ScanIncompleteReason::StructureUnresolved);
        return scan;
    };
    scan.records.push(context.record(
        "vendor",
        Some("vendor"),
        String::from_utf8_lossy(vendor).into_owned(),
    ));

    let Some(count_bytes) = payload.get(cursor..cursor.saturating_add(4)) else {
        scan.mark(ScanIncompleteReason::StructureUnresolved);
        return scan;
    };
    let count = u32::from_le_bytes(count_bytes.try_into().expect("4 bytes were checked")) as usize;
    cursor += 4;

    let mut emitted = 0usize;
    for _ in 0..count {
        // 件数上限の判定より先にエントリの長さ前置と境界を検証する。
        let Some((entry, next)) = read_string(payload, cursor) else {
            scan.mark(ScanIncompleteReason::StructureUnresolved);
            return scan;
        };
        cursor = next;
        if emitted >= MAX_TAGS_PER_BLOCK {
            // 件数上限。このブロックの残りを打ち切る。
            scan.mark(ScanIncompleteReason::LimitReached);
            return scan;
        }
        if entry.len() > MAX_VALUE_BYTES {
            // 単一タグ値の上限。そのタグだけをスキップする。
            scan.mark(ScanIncompleteReason::LimitReached);
            continue;
        }
        emitted += 1;
        scan.records.push(context.entry_record(entry));
    }
    scan
}

/// 長さ前置（u32 LE）のバイト列を読む。`(値, 次の位置)` を返す。
fn read_string(payload: &[u8], offset: usize) -> Option<(&[u8], usize)> {
    let length_bytes = payload.get(offset..offset.checked_add(4)?)?;
    let length = u32::from_le_bytes(length_bytes.try_into().ok()?) as usize;
    let start = offset.checked_add(4)?;
    let end = start.checked_add(length)?;
    Some((payload.get(start..end)?, end))
}

impl CommentScan {
    fn mark(&mut self, reason: ScanIncompleteReason) {
        self.incomplete = crate::extract::merge_incomplete(self.incomplete, Some(reason));
    }
}

/// レコード組み立てに共通な文脈。
struct Context<'a> {
    source: Source,
    prefix_tokens: &'a [String],
    fallback_unproven: bool,
}

impl Context<'_> {
    fn record(&self, label: &str, keyword: Option<&str>, body: String) -> RecordView<'static> {
        let mut tokens = DetailTokens::new();
        if self.fallback_unproven {
            tokens.push_token(crate::record::AV_FALLBACK_UNPROVEN);
        }
        for token in self.prefix_tokens {
            tokens.push_token(token.clone());
        }
        RecordView {
            source: self.source,
            label: Cow::Owned(label.to_owned()),
            body: Cow::Owned(body),
            keyword: keyword.map(|keyword| Cow::Owned(keyword.to_owned())),
            detail: tokens.finish(),
        }
    }

    /// 1エントリ（`KEY=VALUE` またはキー無し）を1レコードにする。
    fn entry_record(&self, entry: &[u8]) -> RecordView<'static> {
        match entry.iter().position(|byte| *byte == b'=') {
            Some(position) => {
                let key = String::from_utf8_lossy(&entry[..position]).into_owned();
                let value = String::from_utf8_lossy(&entry[position + 1..]).into_owned();
                let label = av_keys::lookup_ignore_ascii_case(&key)
                    .map_or_else(|| key.clone(), |registered| registered.label.to_owned());
                self.record(&label, Some(&key), value)
            }
            // `=` を持たないエントリ。キーが無いので汎用ラベルで本文だけ残す
            // （回収を絞らない。§0-1）。
            None => self.record(
                KEYLESS_LABEL,
                None,
                String::from_utf8_lossy(entry).into_owned(),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, KEYLESS_LABEL, MAX_TAGS_PER_BLOCK};
    use crate::extract::ScanIncompleteReason;
    use crate::record::Source;

    fn u32le(value: usize) -> [u8; 4] {
        (value as u32).to_le_bytes()
    }

    fn comment(vendor: &str, entries: &[&str]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&u32le(vendor.len()));
        payload.extend_from_slice(vendor.as_bytes());
        payload.extend_from_slice(&u32le(entries.len()));
        for entry in entries {
            payload.extend_from_slice(&u32le(entry.len()));
            payload.extend_from_slice(entry.as_bytes());
        }
        payload
    }

    fn bodies<'a>(records: &'a [crate::record::RecordView<'static>]) -> Vec<&'a str> {
        records.iter().map(|record| record.body.as_ref()).collect()
    }

    #[test]
    fn reports_the_vendor_as_its_own_record() {
        let payload = comment("Lavf62.12.102", &["prompt=a cat"]);
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert_eq!(scan.incomplete, None);
        assert_eq!(bodies(&scan.records), ["Lavf62.12.102", "a cat"]);
        assert_eq!(scan.records[0].label, "vendor");
        assert_eq!(scan.records[0].keyword.as_deref(), Some("vendor"));
        assert_eq!(scan.records[1].label, "prompt");
    }

    #[test]
    fn matches_keys_case_insensitively_without_folding_the_names() {
        let payload = comment(
            "vendor",
            &["PROMPT=upper", "prompt=lower", "WorkFlow=mixed"],
        );
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert_eq!(bodies(&scan.records), ["vendor", "upper", "lower", "mixed"]);
        assert_eq!(
            scan.records
                .iter()
                .map(|record| record.keyword.as_deref())
                .collect::<Vec<_>>(),
            [Some("vendor"), Some("PROMPT"), Some("prompt"), Some("WorkFlow")]
        );
        assert_eq!(
            scan.records
                .iter()
                .map(|record| record.label.as_ref())
                .collect::<Vec<_>>(),
            ["vendor", "prompt", "prompt", "workflow"]
        );
    }

    #[test]
    fn splits_at_the_first_equals_sign_only() {
        let payload = comment("vendor", &["prompt=a=b=c", "=empty-key"]);
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert_eq!(bodies(&scan.records), ["vendor", "a=b=c", "empty-key"]);
        assert_eq!(scan.records[1].keyword.as_deref(), Some("prompt"));
        assert_eq!(scan.records[2].keyword.as_deref(), Some(""));
    }

    #[test]
    fn unregistered_keys_keep_the_key_as_their_label() {
        let payload = comment("vendor", &["CUSTOM_KEY=value"]);
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert_eq!(scan.records[1].label, "CUSTOM_KEY");
        assert_eq!(scan.records[1].keyword.as_deref(), Some("CUSTOM_KEY"));
    }

    #[test]
    fn entries_without_an_equals_sign_are_kept_with_a_generic_label() {
        let payload = comment("vendor", &["no separator here"]);
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert_eq!(bodies(&scan.records), ["vendor", "no separator here"]);
        assert_eq!(scan.records[1].label, KEYLESS_LABEL);
        assert_eq!(scan.records[1].keyword, None);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn block_larger_than_the_limit_is_skipped_as_incomplete() {
        // 64 MB 上限（§6.4.0）。FLAC のブロック長は 24 ビットだが、Ogg の
        // コメントパケットはこの上限に到達し得るため共用部品側で固定する。
        let payload = vec![0u8; super::MAX_BLOCK_BYTES + 1];
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn malformed_entry_at_the_count_limit_is_structure_unresolved() {
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_le_bytes()); // vendor empty
        payload.extend_from_slice(&((MAX_TAGS_PER_BLOCK + 1) as u32).to_le_bytes());
        for _ in 0..MAX_TAGS_PER_BLOCK {
            payload.extend_from_slice(&2u32.to_le_bytes());
            payload.extend_from_slice(b"K=");
        }
        // 4097 件目は長さ前置が途中で切れている。
        payload.extend_from_slice(&[0xFF, 0xFF]);
        let scan = parse(&payload, Source::FlacComment, &[], false);
        assert_eq!(scan.records.len(), MAX_TAGS_PER_BLOCK + 1);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
        assert_ne!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn tag_count_limit_truncates_the_block() {
        let entries: Vec<String> = (0..=MAX_TAGS_PER_BLOCK)
            .map(|index| format!("KEY{index}=v{index}"))
            .collect();
        let entry_refs: Vec<&str> = entries.iter().map(String::as_str).collect();
        let payload = comment("vendor", &entry_refs);
        let scan = parse(&payload, Source::FlacComment, &[], false);
        // vendor 1 件＋上限までのタグ。
        assert_eq!(scan.records.len(), MAX_TAGS_PER_BLOCK + 1);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn prefix_tokens_and_the_fallback_mark_come_first() {
        let payload = comment("vendor", &["prompt=a cat"]);
        let scan = parse(
            &payload,
            Source::OggComment,
            &["stream=0".to_owned()],
            true,
        );
        assert_eq!(
            scan.records[1].detail.as_deref(),
            Some("av-fallback-unproven;stream=0")
        );
    }

    #[test]
    fn truncated_payloads_are_reported_complete_upto_the_break() {
        let payload = comment("vendor", &["prompt=a cat"]);
        for length in 0..payload.len() {
            let scan = parse(&payload[..length], Source::FlacComment, &[], false);
            if length < payload.len() {
                assert!(
                    scan.incomplete.is_some() || scan.records.len() < 2,
                    "length {length} should not produce every record"
                );
            }
        }
    }
}
