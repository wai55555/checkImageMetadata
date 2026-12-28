//! 動画・音声の対象キー登録表（仕様書 FR-AV-02 / §6.3 / §6.4.6）。
//!
//! 登録表は回収のホワイトリストではない。対象メタデータブロック内のキーは登録外も
//! 含めて全てレコード化し、この表は既知キーへのラベルと役割（生成／workflow／付随）
//! の付与にだけ使う。利用側は [`role_of`] / [`role_of_ignore_ascii_case`] で分類し、
//! レコードのラベル文字列から役割を推測しない。
//!
//! キー照合の大文字小文字不問は Vorbis comment と Matroska Tags にだけ適用する
//! （`PROMPT` = `prompt`）。ISOBMFF の mdta キーと ID3 のフレーム ID は完全一致で
//! 照合する。

/// キーの役割。`Unregistered` は登録表に無いキーを表す（回収はされる）。
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum AvKeyRole {
    /// 生成入力・生成パラメータ（プロンプト等）。
    Generation,
    /// 生成グラフ・workflow。
    Workflow,
    /// 付随情報（曲名、エンコーダ名等）。回収の対象ではある。
    Ancillary,
    /// 登録表に無いキー。
    Unregistered,
}

impl AvKeyRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Generation => "generation",
            Self::Workflow => "workflow",
            Self::Ancillary => "ancillary",
            Self::Unregistered => "unregistered",
        }
    }
}

/// 登録表の1項目。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AvKeyEntry {
    /// 正規キー（コンテナ非依存の表記）。
    pub key: &'static str,
    /// 表示用ラベル。
    pub label: &'static str,
    /// 役割。
    pub role: AvKeyRole,
}

const fn entry(key: &'static str, label: &'static str, role: AvKeyRole) -> AvKeyEntry {
    AvKeyEntry { key, label, role }
}

use AvKeyRole::{Ancillary, Generation, Workflow};

/// 登録表の正本。生成キー → workflow キー → 付随キーの順に並べる。
static AV_KEYS: [AvKeyEntry; 58] = [
    // 生成キー。
    entry("prompt", "prompt", Generation),
    entry("parameters", "Stable Diffusion (A1111)", Generation),
    entry("generation_data", "generation_data", Generation),
    entry("invokeai_metadata", "InvokeAI", Generation),
    entry("positiveprompt", "positiveprompt", Generation),
    entry("negativeprompt", "negativeprompt", Generation),
    entry("uc", "uc", Generation),
    entry("generationparameters", "generationparameters", Generation),
    entry("sd-metadata", "sd-metadata", Generation),
    entry("sui_image_params", "SwarmUI [Params]", Generation),
    entry("sui_extra_data", "SwarmUI [Extra]", Generation),
    entry("Dream", "InvokeAI (Legacy)", Generation),
    entry("use_stable_diffusion_model", "Easy Diffusion", Generation),
    entry("ai_prompt", "ai_prompt", Generation),
    entry("aipromptinformation", "AI Prompt Information", Generation),
    entry("digitalsourcetype", "Digital Source Type", Generation),
    // workflow キー。
    entry("workflow", "workflow", Workflow),
    entry("invokeai_workflow", "InvokeAI Workflow", Workflow),
    entry("invokeai_graph", "InvokeAI Graph", Workflow),
    entry("comfy_workflow", "ComfyUI Workflow", Workflow),
    // 付随キー（mdta / ilst の正規キー表記）。
    entry("title", "Title", Ancillary),
    entry("comment", "Comment", Ancillary),
    entry("description", "Description", Ancillary),
    entry("artist", "Artist", Ancillary),
    entry("album", "Album", Ancillary),
    entry("album_artist", "Album Artist", Ancillary),
    entry("encoder", "Encoder", Ancillary),
    entry("encoded_by", "Encoded By", Ancillary),
    entry("model", "Model", Ancillary),
    entry("software", "Software", Ancillary),
    entry("make", "Make", Ancillary),
    entry("author", "Author", Ancillary),
    entry("composer", "Composer", Ancillary),
    entry("lyrics", "Lyrics", Ancillary),
    entry("genre", "Genre", Ancillary),
    entry("date", "Date", Ancillary),
    entry("copyright", "Copyright", Ancillary),
    entry("publisher", "Publisher", Ancillary),
    entry("keywords", "Keywords", Ancillary),
    entry("location", "Location", Ancillary),
    entry("vendor", "Vendor", Ancillary),
    entry("muxingapp", "Muxing App", Ancillary),
    entry("writingapp", "Writing App", Ancillary),
    // QuickTime / iTunes の ©xxx 表記。
    entry("\u{a9}cmt", "Comment", Ancillary),
    entry("\u{a9}des", "Description", Ancillary),
    entry("\u{a9}nam", "Title", Ancillary),
    entry("\u{a9}too", "Encoder", Ancillary),
    entry("\u{a9}ART", "Artist", Ancillary),
    entry("\u{a9}alb", "Album", Ancillary),
    entry("\u{a9}gen", "Genre", Ancillary),
    entry("\u{a9}day", "Date", Ancillary),
    entry("\u{a9}cpy", "Copyright", Ancillary),
    entry("\u{a9}lyr", "Lyrics", Ancillary),
    entry("\u{a9}wrt", "Composer", Ancillary),
    entry("\u{a9}grp", "Grouping", Ancillary),
    entry("\u{a9}swr", "Software", Ancillary),
    entry("\u{a9}enc", "Encoded By", Ancillary),
    entry("\u{a9}xyz", "Location", Ancillary),
];

/// 大文字小文字を区別してキーを引く（ISOBMFF mdta / ID3 用）。
pub fn lookup(key: &str) -> Option<&'static AvKeyEntry> {
    AV_KEYS.iter().find(|entry| entry.key == key)
}

/// 大文字小文字を区別せずキーを引く（Vorbis comment / Matroska Tags 用）。
///
/// 引けるのはラベル付けの照合だけであり、大文字小文字だけが違うタグ同士を
/// 同一視して畳むことには使わない。
pub fn lookup_ignore_ascii_case(key: &str) -> Option<&'static AvKeyEntry> {
    AV_KEYS
        .iter()
        .find(|entry| entry.key.eq_ignore_ascii_case(key))
}

/// キーの役割を返す。登録表に無いキーは [`AvKeyRole::Unregistered`]。
pub fn role_of(key: &str) -> AvKeyRole {
    lookup(key).map_or(AvKeyRole::Unregistered, |entry| entry.role)
}

/// 大文字小文字を区別しない版の [`role_of`]。
pub fn role_of_ignore_ascii_case(key: &str) -> AvKeyRole {
    lookup_ignore_ascii_case(key).map_or(AvKeyRole::Unregistered, |entry| entry.role)
}

/// 登録表の全項目（テストと派生プロジェクトの照会用）。
pub fn registered() -> impl Iterator<Item = &'static AvKeyEntry> {
    AV_KEYS.iter()
}

/// mdta `keys` の名前を正規化した結果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NormalizedKey<'a> {
    /// 正規キー。完全修飾名なら最後の要素。
    pub key: &'a str,
    /// 完全修飾名だった場合の元の全体。`keyword` に保持する。
    pub fully_qualified: Option<&'a str>,
}

#[cfg(test)]
thread_local! {
    static NORMALIZE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_normalize_calls() {
    NORMALIZE_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(crate) fn normalize_call_count() -> usize {
    NORMALIZE_CALLS.with(|calls| calls.get())
}

/// mdta `keys` の各エントリの「名前」を正規キーへ正規化する。
///
/// 名前空間（4バイト）は呼び出し側で落としてから渡す。名前側がドット区切りの
/// 完全修飾名（`com.apple.quicktime.prompt` 等）の場合は最後の要素を正規キーとし、
/// 元の全体は [`NormalizedKey::fully_qualified`] に残す。
pub fn normalize_mdta_name(name: &str) -> NormalizedKey<'_> {
    #[cfg(test)]
    NORMALIZE_CALLS.with(|calls| calls.set(calls.get() + 1));
    let name = name.trim_end_matches('\0');
    match name.rsplit_once('.') {
        Some((_, leaf)) if !leaf.is_empty() => NormalizedKey {
            key: leaf,
            fully_qualified: Some(name),
        },
        _ => NormalizedKey {
            key: name,
            fully_qualified: None,
        },
    }
}

/// レコードの `label` と `keyword` をキーから決める。
///
/// 登録済みキーは登録表のラベル、登録外キーはキー名そのものを汎用ラベルとして返す
/// （回収は絞らない）。`keyword` は完全修飾名があればそれを、無ければ正規キーを使う。
pub fn label_and_keyword<'a>(normalized: NormalizedKey<'a>) -> (&'a str, &'a str) {
    let keyword = normalized.fully_qualified.unwrap_or(normalized.key);
    match lookup(normalized.key) {
        Some(entry) => (entry.label, keyword),
        // 登録外キーはキー名そのものを汎用ラベルとして返す（情報を落とさない）。
        None => (normalized.key, keyword),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        lookup, lookup_ignore_ascii_case, normalize_mdta_name, registered, role_of,
        role_of_ignore_ascii_case, AvKeyRole,
    };

    #[test]
    fn registered_keys_report_their_roles() {
        assert_eq!(role_of("prompt"), AvKeyRole::Generation);
        assert_eq!(role_of("parameters"), AvKeyRole::Generation);
        assert_eq!(role_of("invokeai_metadata"), AvKeyRole::Generation);
        assert_eq!(role_of("workflow"), AvKeyRole::Workflow);
        assert_eq!(role_of("invokeai_workflow"), AvKeyRole::Workflow);
        assert_eq!(role_of("invokeai_graph"), AvKeyRole::Workflow);
        assert_eq!(role_of("comment"), AvKeyRole::Ancillary);
        assert_eq!(role_of("\u{a9}cmt"), AvKeyRole::Ancillary);
        assert_eq!(role_of("model"), AvKeyRole::Ancillary);
    }

    #[test]
    fn unregistered_keys_report_no_role_but_stay_lookupable() {
        assert_eq!(role_of("some_custom_key"), AvKeyRole::Unregistered);
        assert!(lookup("some_custom_key").is_none());
        // 大文字小文字を区別する照合では `PROMPT` は未登録（ISOBMFF mdta 用）。
        assert_eq!(role_of("PROMPT"), AvKeyRole::Unregistered);
        // Vorbis comment / Matroska Tags 用の照合では `PROMPT` を prompt として扱う。
        assert_eq!(role_of_ignore_ascii_case("PROMPT"), AvKeyRole::Generation);
        assert_eq!(role_of_ignore_ascii_case("WorkFlow"), AvKeyRole::Workflow);
        assert_eq!(
            lookup_ignore_ascii_case("©CMT").map(|entry| entry.key),
            Some("\u{a9}cmt")
        );
    }

    #[test]
    fn normalization_drops_the_mdta_namespace_and_keeps_the_full_name() {
        let normalized = normalize_mdta_name("prompt");
        assert_eq!(normalized.key, "prompt");
        assert_eq!(normalized.fully_qualified, None);

        let normalized = normalize_mdta_name("com.apple.quicktime.prompt");
        assert_eq!(normalized.key, "prompt");
        assert_eq!(
            normalized.fully_qualified,
            Some("com.apple.quicktime.prompt")
        );

        let normalized = normalize_mdta_name("trailing\0");
        assert_eq!(normalized.key, "trailing");
    }

    #[test]
    fn registry_has_no_duplicate_keys() {
        let entries: Vec<_> = registered().collect();
        for (index, entry) in entries.iter().enumerate() {
            assert!(
                !entries[index + 1..]
                    .iter()
                    .any(|next| next.key == entry.key),
                "duplicate key {}",
                entry.key
            );
            assert!(!entry.label.is_empty());
        }
    }
}
