//! GIF のブロックウォークとメタデータ抽出（仕様書 §6.4.5）。
//!
//! ヘッダ＋論理画面記述子（＋大域カラーテーブル）を飛ばしてブロックを歩き、
//! コメント拡張（0xFE）とアプリケーション拡張（0xFF）を対象にする。LZW 本体は
//! デコードしない（画像記述子はサイズで読み飛ばす）。
//!
//! GIF の XMP は特殊な格納形式である（Adobe XMP Specification Part 3）:
//! 識別子 `XMP DataXMP` の直後に XMP パケットがサブブロック化されず raw で続き、
//! その直後に 258 バイトのマジックトレーラが付く。パケットは `<?xpacket end` の
//! 終端（またはトレーラの開始パターン）までを切り出し、既存の [`crate::xmp`] へ
//! 渡す。トレーラは 258 バイトを読み飛ばす。

use std::borrow::Cow;

use crate::extract::{Format, ScanIncompleteReason};
use crate::record::{self, DetailTokens, RecordView, Source};
use crate::xmp;

/// メタデータブロック1個の上限（コメント全体）。§6.4.0。
const MAX_BLOCK_BYTES: usize = 64 * 1024 * 1024;
/// ファイルあたりのレコード総数上限。§6.4.0。
const MAX_TOTAL_RECORDS: usize = 16384;
/// ブロックあたりのタグ件数上限（コメント拡張の件数）。§6.4.0。
const MAX_COMMENTS: usize = 4096;
/// ヘッダ辿りの歩数上限。§6.4.0。
const MAX_STEPS: usize = 1_000_000;

const SIGNATURES: [&[u8; 6]; 2] = [b"GIF87a", b"GIF89a"];
const BLOCK_EXTENSION: u8 = 0x21;
const BLOCK_IMAGE: u8 = 0x2C;
const BLOCK_TRAILER: u8 = 0x3B;
const EXTENSION_COMMENT: u8 = 0xFE;
const EXTENSION_APPLICATION: u8 = 0xFF;
const XMP_IDENTIFIER: &[u8] = b"XMP DataXMP";
/// XMP の生パケットに続くマジックトレーラの長さ。
const XMP_TRAILER_LEN: usize = 258;
/// トレーラの開始パターン（0x01, 0xFF, 0xFE, 0xFD, …）。
const XMP_TRAILER_START: [u8; 4] = [0x01, 0xFF, 0xFE, 0xFD];
const XMP_PACKET_END_MARKER: &[u8] = b"<?xpacket end";

/// GIF の走査結果。
pub struct GifScan {
    pub format: Format,
    pub records: Vec<RecordView<'static>>,
    /// 未完の理由（完了なら None）。§6.4.6。
    pub incomplete: Option<ScanIncompleteReason>,
}

/// マジックバイトから GIF を判定する（`GIF87a` / `GIF89a` の両方）。
pub fn detect(bytes: &[u8]) -> Option<Format> {
    let signature = bytes.get(..6)?;
    SIGNATURES
        .iter()
        .any(|known| signature == known.as_slice())
        .then_some(Format::Gif)
}

/// GIF を走査する。GIF でなければ None。
pub fn scan(bytes: &[u8]) -> Option<GifScan> {
    let format = detect(bytes)?;
    let mut walker = Walker::new();
    let Some(descriptor) = bytes.get(6..13) else {
        walker.mark(ScanIncompleteReason::StructureUnresolved);
        return Some(walker.finish(format));
    };
    let mut cursor = 13usize;
    if let Some(skip) = color_table_len(descriptor[4]) {
        cursor = cursor.saturating_add(skip);
        if cursor > bytes.len() {
            // 宣言された大域カラーテーブルがファイル末尾を超えている。後続ブロックの
            // 有無を判定できないため未完とする。
            walker.mark(ScanIncompleteReason::StructureUnresolved);
            return Some(walker.finish(format));
        }
    }
    walker.walk(bytes, cursor);
    Some(walker.finish(format))
}

/// パックトフィールドの大域／局所カラーテーブル長。
fn color_table_len(packed: u8) -> Option<usize> {
    if packed & 0x80 == 0 {
        return None;
    }
    let size = 3usize << ((packed & 0x07) + 1);
    Some(size)
}

struct Walker {
    records: Vec<RecordView<'static>>,
    incomplete: Option<ScanIncompleteReason>,
    steps: usize,
    /// 再同期など復旧経路を通ったか（以後のレコードに印を付ける）。
    unproven: bool,
}

impl Walker {
    fn new() -> Self {
        Self {
            records: Vec::new(),
            incomplete: None,
            steps: 0,
            unproven: false,
        }
    }

    fn mark(&mut self, reason: ScanIncompleteReason) {
        // 構造の未解決を上限打ち切りより優先する。
        match self.incomplete {
            None => self.incomplete = Some(reason),
            Some(ScanIncompleteReason::StructureUnresolved) => {}
            Some(_) if reason == ScanIncompleteReason::StructureUnresolved => {
                self.incomplete = Some(reason);
            }
            Some(_) => {}
        }
    }

    fn tick(&mut self) -> bool {
        if self.steps >= MAX_STEPS {
            self.mark(ScanIncompleteReason::LimitReached);
            return false;
        }
        self.steps += 1;
        true
    }

    fn push(&mut self, mut record: RecordView<'static>) {
        if self.records.len() >= MAX_TOTAL_RECORDS {
            self.mark(ScanIncompleteReason::LimitReached);
            return;
        }
        if self.unproven {
            record.detail = Some(match record.detail {
                Some(detail) => Cow::Owned(format!("{};{}", record::AV_FALLBACK_UNPROVEN, detail)),
                None => Cow::Borrowed(record::AV_FALLBACK_UNPROVEN),
            });
        }
        self.records.push(record);
    }

    fn finish(self, format: Format) -> GifScan {
        GifScan {
            format,
            records: self.records,
            incomplete: self.incomplete,
        }
    }

    fn walk(&mut self, bytes: &[u8], start: usize) {
        let mut cursor = start;
        let mut comments = 0usize;
        let mut saw_trailer = false;
        let mut stopped_by_limit = false;
        while cursor < bytes.len() {
            if !self.tick() {
                stopped_by_limit = true;
                break;
            }
            match bytes[cursor] {
                BLOCK_TRAILER => {
                    saw_trailer = true;
                    break;
                }
                BLOCK_IMAGE => {
                    let Some(next) = skip_image(bytes, cursor) else {
                        self.mark(ScanIncompleteReason::StructureUnresolved);
                        break;
                    };
                    cursor = next;
                }
                BLOCK_EXTENSION => {
                    let is_comment = bytes.get(cursor + 1) == Some(&EXTENSION_COMMENT);
                    // 件数上限に達したコメントはレコードにせず、ブロックとしては
                    // 読み飛ばして走査を続ける（後続の XMP 等を落とさない）。
                    let emit_comment = !is_comment || comments < MAX_COMMENTS;
                    if is_comment && !emit_comment {
                        self.mark(ScanIncompleteReason::LimitReached);
                    }
                    let Some(next) = self.handle_extension(bytes, cursor, emit_comment) else {
                        break;
                    };
                    if is_comment && emit_comment {
                        comments += 1;
                    }
                    cursor = next;
                }
                _ => {
                    // 未知のバイト。次のブロック導入子を探して再同期する。
                    let Some(found) = find_resync(bytes, cursor + 1) else {
                        self.mark(ScanIncompleteReason::StructureUnresolved);
                        break;
                    };
                    self.unproven = true;
                    self.mark(ScanIncompleteReason::StructureUnresolved);
                    cursor = found;
                }
            }
        }
        if !saw_trailer && !stopped_by_limit {
            // 終端子（0x3B）に到達せずに末尾へ達した。後ろにブロックが続いていた
            // 可能性を排除できない。歩数上限で止まった場合は LimitReached のまま。
            self.mark(ScanIncompleteReason::StructureUnresolved);
        }
    }

    /// 拡張ブロックを処理し、次のブロック位置を返す。
    ///
    /// `emit_comment` が false のときはコメントのレコード化だけを行わない。
    fn handle_extension(
        &mut self,
        bytes: &[u8],
        cursor: usize,
        emit_comment: bool,
    ) -> Option<usize> {
        let Some(&label) = bytes.get(cursor + 1) else {
            self.mark(ScanIncompleteReason::StructureUnresolved);
            return None;
        };
        match label {
            EXTENSION_COMMENT => {
                let Some((data, next)) = read_sub_blocks(bytes, cursor + 2) else {
                    self.mark(ScanIncompleteReason::StructureUnresolved);
                    return None;
                };
                if data.len() > MAX_BLOCK_BYTES {
                    // ブロック上限。このブロックをスキップして続行する。
                    self.mark(ScanIncompleteReason::LimitReached);
                    return Some(next);
                }
                if emit_comment {
                    self.push_comment(&data);
                }
                Some(next)
            }
            EXTENSION_APPLICATION => {
                let Some(&block_size) = bytes.get(cursor + 2) else {
                    self.mark(ScanIncompleteReason::StructureUnresolved);
                    return None;
                };
                let identifier_start = cursor + 3;
                let identifier_end = identifier_start.checked_add(usize::from(block_size))?;
                let identifier = bytes.get(identifier_start..identifier_end)?;
                if identifier == XMP_IDENTIFIER {
                    return self.handle_xmp(bytes, identifier_end);
                }
                // 識別子ブロックもサブブロックの一部として読み飛ばす。
                let Some((_, next)) = read_sub_blocks(bytes, cursor + 2) else {
                    self.mark(ScanIncompleteReason::StructureUnresolved);
                    return None;
                };
                Some(next)
            }
            _ => {
                let Some((_, next)) = read_sub_blocks(bytes, cursor + 2) else {
                    self.mark(ScanIncompleteReason::StructureUnresolved);
                    return None;
                };
                Some(next)
            }
        }
    }

    /// コメント拡張を1レコードにする（JSON の解釈はしない）。
    fn push_comment(&mut self, data: &[u8]) {
        let mut tokens = DetailTokens::new();
        tokens.push_token("origin=gif-comment");
        self.push(RecordView {
            source: Source::GifComment,
            label: Cow::Borrowed("Comment"),
            body: Cow::Owned(String::from_utf8_lossy(data).into_owned()),
            keyword: Some(Cow::Borrowed("comment")),
            detail: tokens.finish(),
        });
    }

    /// `XMP DataXMP` の直後から raw で続く XMP パケットを切り出す。
    fn handle_xmp(&mut self, bytes: &[u8], start: usize) -> Option<usize> {
        let limit = bytes
            .len()
            .min(start.saturating_add(xmp::XMP_PACKET_LIMIT));
        let window = bytes.get(start..limit)?;
        let (packet_end, trailer_start) = match memchr::memmem::find(window, XMP_PACKET_END_MARKER)
        {
            Some(offset) => {
                let after = start + offset;
                match memchr::memmem::find(bytes.get(after..limit)?, b"?>") {
                    Some(close) => (after + close + 2, None),
                    None => (after, None),
                }
            }
            None => match find_bytes(bytes, start, limit, &XMP_TRAILER_START) {
                Some(trailer) => (trailer, Some(trailer)),
                None => {
                    // 終端が判定できない。以降のブロック位置も決められない。
                    self.mark(ScanIncompleteReason::StructureUnresolved);
                    return None;
                }
            },
        };
        let packet = bytes.get(start..packet_end)?;
        for record in xmp::parse(packet, Source::GifXmp) {
            self.push(own_record(&record));
        }
        // トレーラはサブブロックとして読み飛ばせる形になっている。
        let after_trailer = trailer_start
            .unwrap_or(packet_end)
            .saturating_add(XMP_TRAILER_LEN);
        if after_trailer > bytes.len() {
            // トレーラが欠けている。ここで歩行を終えるが、対象ブロックは読めている。
            return Some(bytes.len());
        }
        Some(after_trailer)
    }
}

/// 長さ前置のサブブロック列を連結して読む。`(データ, 次の位置)`。
fn read_sub_blocks(bytes: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    let mut data = Vec::new();
    let mut cursor = start;
    loop {
        let length = usize::from(*bytes.get(cursor)?);
        cursor = cursor.checked_add(1)?;
        if length == 0 {
            return Some((data, cursor));
        }
        let end = cursor.checked_add(length)?;
        data.extend_from_slice(bytes.get(cursor..end)?);
        if data.len() > MAX_BLOCK_BYTES {
            // 上限を超えた分は読み捨てる（呼び出し側がスキップを記録する）。
            data.truncate(MAX_BLOCK_BYTES + 1);
        }
        cursor = end;
    }
}

/// 画像記述子を読み飛ばし、次のブロック位置を返す。LZW 本体はデコードしない。
fn skip_image(bytes: &[u8], cursor: usize) -> Option<usize> {
    // 記述子本体 9 バイト（導入子は除く）。
    let descriptor = bytes.get(cursor + 1..cursor + 10)?;
    let packed = descriptor[8];
    let mut next = cursor + 10;
    if let Some(table) = color_table_len(packed) {
        next = next.checked_add(table)?;
    }
    // LZW 最小符号長 1 バイト＋サブブロック列。
    let (_, after) = read_sub_blocks(bytes, next.checked_add(1)?)?;
    Some(after)
}

/// 次のブロック導入子（拡張・画像記述子・終端子）を探す。
fn find_resync(bytes: &[u8], from: usize) -> Option<usize> {
    bytes
        .iter()
        .enumerate()
        .skip(from)
        .find(|(_, byte)| matches!(**byte, BLOCK_EXTENSION | BLOCK_IMAGE | BLOCK_TRAILER))
        .map(|(index, _)| index)
}

fn find_bytes(bytes: &[u8], from: usize, to: usize, needle: &[u8]) -> Option<usize> {
    let haystack = bytes.get(from..to)?;
    memchr::memmem::find(haystack, needle).map(|offset| from + offset)
}

/// XMP のレコード（入力からの借用を含み得る）を所有化する。
fn own_record(record: &RecordView<'_>) -> RecordView<'static> {
    RecordView {
        source: record.source,
        label: Cow::Owned(record.label.to_string()),
        body: Cow::Owned(record.body.to_string()),
        keyword: record
            .keyword
            .as_ref()
            .map(|value| Cow::Owned(value.to_string())),
        detail: record
            .detail
            .as_ref()
            .map(|value| Cow::Owned(value.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::{detect, scan, GifScan, MAX_BLOCK_BYTES, XMP_TRAILER_LEN};
    use crate::extract::{Format, ScanIncompleteReason};
    use crate::record::{Source, AV_FALLBACK_UNPROVEN};

    // ---- 合成フィクスチャ ----

    fn sub_blocks(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for chunk in data.chunks(255) {
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
        out.push(0);
        out
    }

    fn header(signature: &[u8; 6]) -> Vec<u8> {
        let mut out = signature.to_vec();
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        // 大域カラーテーブルあり（2 色）＋背景色＋アスペクト比。
        out.extend_from_slice(&[0x80, 0, 0]);
        out.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        out
    }

    fn comment(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x21, 0xFE];
        out.extend_from_slice(&sub_blocks(data));
        out
    }

    fn application(identifier: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x21, 0xFF, identifier.len() as u8];
        out.extend_from_slice(identifier);
        out.extend_from_slice(&sub_blocks(data));
        out
    }

    /// 画像1枚分（局所カラーテーブルあり）。
    fn image(with_local_table: bool) -> Vec<u8> {
        let mut out = vec![0x2C];
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.push(if with_local_table { 0x80 } else { 0x00 });
        if with_local_table {
            out.extend_from_slice(&[0, 0, 0, 255, 255, 255]);
        }
        out.push(2); // LZW 最小符号長
        out.extend_from_slice(&sub_blocks(&[0x44, 0x01]));
        out
    }

    fn gif(signature: &[u8; 6], blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut out = header(signature);
        for block in blocks {
            out.extend_from_slice(block);
        }
        out.push(0x3B);
        out
    }

    /// XMP アプリケーション拡張（raw パケット＋マジックトレーラ）。
    fn xmp_block(packet: &[u8]) -> Vec<u8> {
        let mut out = vec![0x21, 0xFF, 11];
        out.extend_from_slice(b"XMP DataXMP");
        out.extend_from_slice(packet);
        out.extend_from_slice(&trailer());
        out
    }

    /// 258 バイトのマジックトレーラ（0x01, 0xFF, 0xFE, …, 0x01, 0x00, 0x00）。
    fn trailer() -> Vec<u8> {
        let mut out = vec![0x01u8];
        for value in (1u8..=255).rev() {
            out.push(value);
        }
        out.extend_from_slice(&[0, 0]);
        assert_eq!(out.len(), XMP_TRAILER_LEN);
        out
    }

    fn xmp_packet(description: &str) -> Vec<u8> {
        format!(
            "<?xpacket begin=\"\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\
<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'>\
<rdf:Description xmlns:d='http://purl.org/dc/elements/1.1/'><d:description>{description}</d:description></rdf:Description>\
</rdf:RDF></x:xmpmeta><?xpacket end=\"w\"?>"
        )
        .into_bytes()
    }

    fn bodies(scan: &GifScan) -> Vec<&str> {
        scan.records.iter().map(|record| record.body.as_ref()).collect()
    }

    fn details(scan: &GifScan) -> Vec<Option<&str>> {
        scan.records
            .iter()
            .map(|record| record.detail.as_deref())
            .collect()
    }

    // ---- 形式判定 ----

    #[test]
    fn detect_accepts_both_gif_signatures() {
        assert_eq!(detect(b"GIF87a"), Some(Format::Gif));
        assert_eq!(detect(b"GIF89a"), Some(Format::Gif));
        assert_eq!(detect(b"GIF88a"), None);
        assert_eq!(detect(b"GIF"), None);
        assert_eq!(detect(b"\x89PNG\r\n\x1a\n"), None);
        assert_eq!(detect(b""), None);
    }

    // ---- コメント拡張 ----

    #[test]
    fn reads_the_comment_extension_as_raw_text() {
        let file = gif(
            b"GIF89a",
            &[
                comment(br#"{"sui_image_params":{"prompt":"a cat"}}"#),
                image(false),
            ],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(scan.format, Format::Gif);
        assert_eq!(
            bodies(&scan),
            [r#"{"sui_image_params":{"prompt":"a cat"}}"#]
        );
        assert_eq!(scan.records[0].source, Source::GifComment);
        assert_eq!(scan.records[0].label, "Comment");
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn reads_every_comment_extension_in_order() {
        let file = gif(
            b"GIF89a",
            &[
                comment(b"first comment"),
                image(false),
                comment(b"second comment"),
                comment(b"third comment"),
            ],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(
            bodies(&scan),
            ["first comment", "second comment", "third comment"]
        );
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn long_comments_are_joined_across_sub_blocks() {
        let long = "x".repeat(600);
        let file = gif(b"GIF89a", &[comment(long.as_bytes()), image(false)]);
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), [long.as_str()]);
    }

    #[test]
    fn comments_are_read_for_gif87a_too() {
        let file = gif(b"GIF87a", &[comment(b"a gif87a comment")]);
        let scan = scan(&file).expect("gif");
        assert_eq!(scan.format, Format::Gif);
        assert_eq!(bodies(&scan), ["a gif87a comment"]);
    }

    // ---- XMP ----

    #[test]
    fn reads_xmp_from_the_application_extension_and_skips_the_trailer() {
        let file = gif(
            b"GIF89a",
            &[
                xmp_block(&xmp_packet("gif xmp")),
                // トレーラの後ろのブロックも読めること。
                comment(b"after xmp"),
            ],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["gif xmp", "after xmp"]);
        assert_eq!(scan.records[0].source, Source::GifXmp);
        assert_eq!(scan.records[1].source, Source::GifComment);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn xmp_packet_without_an_end_marker_stops_at_the_trailer_pattern() {
        let mut packet = b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'><rdf:Description xmlns:d='http://purl.org/dc/elements/1.1/'><d:description>no end marker</d:description></rdf:Description></rdf:RDF></x:xmpmeta>".to_vec();
        packet.extend_from_slice(&[0x00, 0x00]);
        let file = gif(b"GIF89a", &[xmp_block(&packet), comment(b"after")]);
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["no end marker", "after"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn xmp_without_any_terminator_is_reported_incomplete() {
        let mut block = vec![0x21, 0xFF, 11];
        block.extend_from_slice(b"XMP DataXMP");
        block.extend_from_slice(b"<x:xmpmeta>truncated");
        let file = gif(b"GIF89a", &[block]);
        let scan = scan(&file).expect("gif");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn other_application_extensions_are_skipped() {
        let file = gif(
            b"GIF89a",
            &[
                application(b"NETSCAPE2.0", &[1, 0, 0]),
                comment(b"kept"),
            ],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.incomplete, None);
    }

    // ---- 画像記述子 ----

    #[test]
    fn images_with_local_color_tables_are_skipped_correctly() {
        let file = gif(
            b"GIF89a",
            &[
                image(true),
                comment(b"after local table"),
                image(true),
                comment(b"after second image"),
            ],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["after local table", "after second image"]);
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn other_extensions_are_skipped_by_their_sub_blocks() {
        // グラフィック制御拡張（0xF9）とプレーンテキスト拡張（0x01）。
        let graphic_control = vec![0x21, 0xF9, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
        let mut plain_text = vec![0x21, 0x01, 0x0C];
        plain_text.extend_from_slice(b"\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00");
        let text = {
            let mut block = plain_text;
            block.extend_from_slice(&sub_blocks(b"hello"));
            block
        };
        let file = gif(
            b"GIF89a",
            &[graphic_control, text, comment(b"after extensions")],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["after extensions"]);
        assert_eq!(scan.incomplete, None);
    }

    // ---- 再同期 ----

    #[test]
    fn resynchronises_on_an_unknown_byte_and_marks_later_records() {
        let file = gif(
            b"GIF89a",
            &[vec![0x00, 0x00, 0x00], comment(b"recovered comment")],
        );
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["recovered comment"]);
        assert_eq!(
            details(&scan)[0],
            Some(format!("{AV_FALLBACK_UNPROVEN};origin=gif-comment").as_str())
        );
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_truncated_global_color_table_is_reported_incomplete() {
        // 768 バイトの大域カラーテーブルを宣言し、途中で切る。
        let mut file = b"GIF89a".to_vec();
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&[0x87, 0, 0]); // 256 色の大域カラーテーブル
        file.extend_from_slice(&[0u8; 16]);
        let scan = scan(&file).expect("gif");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- 上限 ----    // ---- 上限 ----

    #[test]
    fn comment_larger_than_the_limit_is_skipped_as_incomplete() {
        let data = vec![b'x'; MAX_BLOCK_BYTES + 1];
        let file = gif(b"GIF89a", &[comment(&data), comment(b"kept")]);
        let scan = scan(&file).expect("gif");
        // 上限を超えたコメントはスキップし、後続のコメントは読む。
        assert_eq!(bodies(&scan), ["kept"]);
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn comment_count_limit_skips_extra_comments_but_keeps_walking() {
        let mut blocks: Vec<Vec<u8>> = (0..4097)
            .map(|index| comment(format!("c{index}").as_bytes()))
            .collect();
        // 上限を超えた後ろにある XMP も読む。
        blocks.push(xmp_block(&xmp_packet("after limit")));
        let file = gif(b"GIF89a", &blocks);
        let scan = scan(&file).expect("gif");
        let comments = scan
            .records
            .iter()
            .filter(|record| record.source == Source::GifComment)
            .count();
        assert_eq!(comments, 4096);
        assert!(bodies(&scan).contains(&"after limit"));
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn a_missing_trailer_is_reported_incomplete() {
        // 終端子 0x3B を置かずに終わる。
        let mut file = header(b"GIF89a");
        file.extend_from_slice(&comment(b"a comment"));
        let scan = scan(&file).expect("gif");
        assert_eq!(bodies(&scan), ["a comment"]);
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    #[test]
    fn a_block_walk_that_reaches_the_step_limit_stops_as_incomplete() {
        // 2 バイトの拡張（0x21 0x01 0x00）を歩数上限より多く並べる。
        let blocks = 1_000_100usize;
        let mut file = header(b"GIF89a");
        file.reserve(blocks * 3);
        for _ in 0..blocks {
            file.extend_from_slice(&[0x21, 0x01, 0x00]);
        }
        file.push(0x3B);
        let scan = scan(&file).expect("gif");
        assert_eq!(scan.incomplete, Some(ScanIncompleteReason::LimitReached));
    }

    #[test]
    fn an_xmp_packet_over_the_packet_limit_yields_no_records() {
        // 16 MB を超えるパケット。終端マーカーは窓の外にあるため未完で打ち切る。
        let mut packet = b"<x:xmpmeta xmlns:x='adobe:ns:meta/'><rdf:RDF xmlns:rdf='http://www.w3.org/1999/02/22-rdf-syntax-ns#'><rdf:Description xmlns:d='http://purl.org/dc/elements/1.1/'><d:description>".to_vec();
        packet.resize(crate::xmp::XMP_PACKET_LIMIT + 4096, b'x');
        packet.extend_from_slice(b"</d:description></rdf:Description></rdf:RDF></x:xmpmeta>");
        let mut block = vec![0x21, 0xFF, 11];
        block.extend_from_slice(b"XMP DataXMP");
        block.extend_from_slice(&packet);
        block.extend_from_slice(&trailer());
        let file = gif(b"GIF89a", &[block]);
        let scan = scan(&file).expect("gif");
        assert!(scan.records.is_empty());
        assert_eq!(
            scan.incomplete,
            Some(ScanIncompleteReason::StructureUnresolved)
        );
    }

    // ---- 負例 ----

    #[test]
    fn a_gif_without_metadata_yields_no_records() {
        let file = gif(b"GIF89a", &[image(false), image(true)]);
        let scan = scan(&file).expect("gif");
        assert!(scan.records.is_empty());
        assert_eq!(scan.incomplete, None);
    }

    #[test]
    fn image_payload_text_is_never_turned_into_records() {
        // 画像データの中にコメント様のバイト列を入れても読まない。
        let mut block = vec![0x2C];
        block.extend_from_slice(&0u16.to_le_bytes());
        block.extend_from_slice(&0u16.to_le_bytes());
        block.extend_from_slice(&1u16.to_le_bytes());
        block.extend_from_slice(&1u16.to_le_bytes());
        block.push(0);
        block.push(2);
        block.extend_from_slice(&sub_blocks(b"\x21\xFE\x0bnot a comment"));
        let file = gif(b"GIF89a", &[block]);
        let scan = scan(&file).expect("gif");
        assert!(scan.records.is_empty());
    }

    #[test]
    fn truncated_inputs_never_panic() {
        let file = gif(
            b"GIF89a",
            &[
                comment(br#"{"prompt":"a cat"}"#),
                xmp_block(&xmp_packet("gif xmp")),
                image(true),
                comment(b"tail"),
            ],
        );
        for length in 0..file.len() {
            let _ = scan(&file[..length]);
            let _ = detect(&file[..length]);
        }
        let garbage: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
        let _ = scan(&garbage);
        let mut with_magic = b"GIF89a".to_vec();
        with_magic.extend_from_slice(&garbage);
        let _ = scan(&with_magic);
    }
}
