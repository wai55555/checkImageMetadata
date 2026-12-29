use std::borrow::Cow;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Source {
    PngText,
    PngExif,
    PngXmp,
    PngStealth,
    JpegExif,
    JpegXmp,
    JpegComment,
    JpegIptc,
    WebpExif,
    WebpXmp,
    TiffXmp,
    /// Stage C step 4 で、IEND 到達も CRC の接続証明も無しに得た PNG のレコード
    /// （REQ-EXT-03(b) / U-4）。分類側では Trailing と同様に弱シグナルとして扱う。
    PngUnproven,
    C2pa,
    Trailing,
    /// ISOBMFF の `meta` atom 内の項（mdta keys/ilst、ilst 直下の ©xxx、freeform）。
    Mp4Meta,
    /// ISOBMFF の `meta` 外、`udta` 直下の旧式 ©xxx テキスト。
    Mp4Legacy,
    /// ISOBMFF の XMP（`udta/XMP_` または XMP 用 uuid atom）。
    Mp4Xmp,
    MatroskaTag,
    FlacComment,
    OggComment,
    Id3,
    RiffInfo,
    GifComment,
    GifXmp,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordView<'a> {
    pub source: Source,
    pub label: Cow<'a, str>,
    pub body: Cow<'a, str>,
    pub keyword: Option<Cow<'a, str>>,
    pub detail: Option<Cow<'a, str>>,
}

pub trait MetadataSink<'a> {
    fn on_record(&mut self, record: &RecordView<'a>);
}

/// REQ-API-01: JPEG COM が A1111 形式であることを示す構造化された印。
/// `RecordView.detail` に設定し、sorter は表示ラベルではなくこの値で判定する。
/// 「両マーカーあり」は中シグナル、「片方のみ」は弱シグナルとして扱う。
pub const JPEG_COM_A1111_BOTH_MARKERS: &str = "a1111-both-markers";
pub const JPEG_COM_A1111_ONE_MARKER: &str = "a1111-one-marker";

/// フォールバック／復旧経路（シグネチャ探索、入れ子サイズ0の復旧等）で得た
/// レコードに付ける構造化された印（仕様書 §6.4.0）。利用側は表示ラベルではなく
/// この値で判定する。
pub const AV_FALLBACK_UNPROVEN: &str = "av-fallback-unproven";

/// `RecordView.detail` のトークン列を組み立てる（仕様書 §6.4.0 の合成規則）。
///
/// detail は `;` 区切りのトークン列とし、順序は「フォールバック印 → 由来 →
/// 対象 → 付帯」の固定順とする。付帯の値（ファイル由来の任意文字列）は
/// `;` と制御文字を取り除いてから入れ、置換が起きた場合は `sanitized` を
/// 付帯の末尾に足す。本文（body）側は raw のまま変えない。
#[derive(Clone, Default)]
pub(crate) struct DetailTokens {
    tokens: Vec<String>,
    sanitized: bool,
}

/// 1 スキャン内でレコードごとに複製するキー・detail トークンの総バイト上限。
pub(crate) const MAX_KEY_CLONE_BYTES: usize = 64 * 1024 * 1024;

/// レコード複製予算。呼び出し側が決める範囲（ID3 は同一ファイル内の全タグ・チャンク、
/// ISOBMFF は meta 全体、Matroska はファイル全体）で共有し、最初の 1 レコードだけは
/// 上限超過でも保持する例外（コスト 0 のレコードも 1 件として例外を消費する）。
#[derive(Clone, Copy)]
pub(crate) struct CloneBudget {
    remaining: usize,
    any: bool,
}

impl CloneBudget {
    pub(crate) fn new() -> Self {
        Self {
            remaining: MAX_KEY_CLONE_BYTES,
            any: false,
        }
    }

    /// コストを課せるか判定し、課せたら予算を消費して true を返す。
    pub(crate) fn try_charge(&mut self, cost: usize) -> bool {
        let allowed = cost <= self.remaining || !self.any;
        if allowed {
            self.any = true;
            self.remaining = self.remaining.saturating_sub(cost);
        }
        allowed
    }
}

impl DetailTokens {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 複製時に保持される detail 文字列の総バイト数（区切りの `;` と `sanitized`
    /// トークンを含む。`finish()` の結果と同じ長さ）。
    pub(crate) fn byte_len(&self) -> usize {
        let mut count = self.tokens.len();
        let mut sum: usize = self.tokens.iter().map(String::len).sum();
        if self.sanitized {
            count += 1;
            sum += "sanitized".len();
        }
        sum.saturating_add(count.saturating_sub(1))
    }

    /// 既に組み立て済みのトークン（`origin=...` 等）をそのまま足す。
    pub(crate) fn push_token(&mut self, token: impl Into<String>) {
        self.tokens.push(token.into());
    }

    /// `name=value` 形式のトークンを足す。値はサニタイズする。
    pub(crate) fn push_value(&mut self, name: &str, value: &str) {
        let (sanitized, changed) = sanitize_detail_value(value);
        if changed {
            self.sanitized = true;
        }
        self.tokens.push(format!("{name}={sanitized}"));
    }

    /// 数値トークンを足す。
    pub(crate) fn push_number(&mut self, name: &str, value: u64) {
        self.tokens.push(format!("{name}={value}"));
    }

    /// 別のトークン列を後ろへ連結する。
    pub(crate) fn extend(&mut self, other: DetailTokens) {
        self.tokens.extend(other.tokens);
        self.sanitized |= other.sanitized;
    }

    pub(crate) fn finish(mut self) -> Option<Cow<'static, str>> {
        if self.sanitized {
            self.tokens.push("sanitized".to_owned());
        }
        if self.tokens.is_empty() {
            None
        } else {
            Some(Cow::Owned(self.tokens.join(";")))
        }
    }
}

#[cfg(test)]
thread_local! {
    static SANITIZED_LEN_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_sanitized_len_calls() {
    SANITIZED_LEN_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(crate) fn sanitized_len_call_count() -> usize {
    SANITIZED_LEN_CALLS.with(|calls| calls.get())
}

/// サニタイズ後の文字列長と、置換が起きたかを確保せずに返す。
pub(crate) fn sanitized_len_and_changed(value: &str) -> (usize, bool) {
    #[cfg(test)]
    SANITIZED_LEN_CALLS.with(|calls| calls.set(calls.get() + 1));
    let mut len = 0usize;
    let mut changed = false;
    for character in value.chars() {
        if character == ';' || character.is_control() {
            len += 1;
            changed = true;
        } else {
            len += character.len_utf8();
        }
    }
    (len, changed)
}

/// 付帯値から `;` と制御文字を取り除く。置換が起きたかを併せて返す。
fn sanitize_detail_value(value: &str) -> (String, bool) {
    let mut sanitized = String::with_capacity(value.len());
    let mut changed = false;
    for character in value.chars() {
        if character == ';' || character.is_control() {
            changed = true;
            if character == ';' {
                sanitized.push(',');
            }
            continue;
        }
        sanitized.push(character);
    }
    (sanitized, changed)
}

#[cfg(test)]
mod tests {
    use super::{sanitize_detail_value, DetailTokens};

    #[test]
    fn detail_tokens_join_in_order_and_mark_sanitized_values() {
        let mut tokens = DetailTokens::new();
        tokens.push_token("av-fallback-unproven");
        tokens.push_token("origin=freeform");
        tokens.push_value("namespace", "com;example\u{7}ns");
        tokens.push_value("desc", "plain");
        assert_eq!(
            tokens.finish().as_deref(),
            Some("av-fallback-unproven;origin=freeform;namespace=com,examplens;desc=plain;sanitized")
        );
    }

    #[test]
    fn detail_tokens_without_content_are_none() {
        assert_eq!(DetailTokens::new().finish(), None);
    }

    #[test]
    fn sanitizing_removes_delimiters_and_control_characters() {
        assert_eq!(
            sanitize_detail_value("a;b\nc"),
            ("a,bc".to_owned(), true)
        );
        assert_eq!(sanitize_detail_value("plain"), ("plain".to_owned(), false));
    }
}
