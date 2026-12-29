# fast_meta v3.0.0

**メジャーリリースです。** 対応形式に動画（MP4 / MOV / M4A、WebM / MKV）、音声・音楽（FLAC、
Ogg Opus / Vorbis、MP3、WAV、AIFF）、アニメーション GIF を追加しました。既存の画像形式
（PNG / JPEG / WebP）の抽出・CLI 出力は変えていません。

AI メタデータを残らず収集するという目的に合わせ、対象メタデータブロック内のキーは登録外も
含めてレコード化し、登録表は「回収の取捨」ではなくラベルと役割（生成／workflow／付随）の
付与に使います。本文の解釈・合成・置換は行いません。

## ハイライト

### 1. 対応形式の追加

| 形式 | 読む対象 | `Source` |
|---|---|---|
| MP4 / MOV / M4A | `moov/udta/meta` の mdta `keys`/`ilst`、`ilst` 直下の ©xxx、freeform 項、旧式 `udta` の国際テキスト、XMP（`udta/XMP_`／XMP 用 uuid atom） | `Mp4Meta` / `Mp4Legacy` / `Mp4Xmp` |
| WebM / MKV | `Segment/Tags`→`Tag`→`SimpleTag`（入れ子可）、Segment `Info` の Title／MuxingApp／WritingApp | `MatroskaTag` |
| FLAC | `VORBIS_COMMENT`（vendor もレコード化）、PICTURE は存在＋バイト長のみ、前置 ID3v2 タグ | `FlacComment` / `Id3` |
| Ogg Opus / Vorbis | OpusTags / Vorbis コメントヘッダ（連結ストリームを全て走査、`stream=<連番>`） | `OggComment` |
| MP3 | ID3v2 2.2 / 2.3 / 2.4（TXXX をキーとして読む、末尾フッタ配置、圧縮フレームの解凍） | `Id3` |
| WAV | `LIST INFO`、`bext`（Description／CodingHistory）、`id3 `／`ID3 ` チャンク、`RF64`／`BW64` の `ds64` | `RiffInfo` / `Id3` |
| AIFF | `ID3 ` チャンクのみ | `Id3` |
| GIF | Comment Extension（複数可）、XMP Application Extension（`XMP DataXMP`） | `GifComment` / `GifXmp` |

- 形式判定はマジックバイトで行い、拡張子に依存しません（`ftyp` の major brand で MP4／MOV／M4A、
  EBML の DocType で WebM／MKV、RIFF のフォームタイプで WAV、`FORM`＋`AIFF` で AIFF、
  `GIF87a`/`GIF89a` で GIF、ID3 ヘッダまたは MPEG フレーム同期で MP3）。
- フォームタイプが `AVI ` の RIFF は対象外です（形式もレコードも返しません）。
- 主経路で触れるのはコンテナヘッダとメタデータブロックだけで、メディア本体（`mdat`、Cluster、
  `data` チャンク、画像データ）には触れません。構造だけでは届かない配置はフォールバック
  （`moov` シグネチャ探索、Matroska の `Tags` 要素 ID 走査、GIF の再同期、壊れた ID3 タグサイズ
  からの `fLaC` 探索）で回収し、回収したレコードには `av-fallback-unproven` を付けます。

### 2. データモデルと API の拡張（メジャー変更）

- `Source` に10値追加: `Mp4Meta` / `Mp4Legacy` / `Mp4Xmp` / `MatroskaTag` / `FlacComment` /
  `OggComment` / `Id3` / `RiffInfo` / `GifComment` / `GifXmp`。
- `Format` に12値追加: `Mp4` / `Mov` / `M4a` / `Mkv` / `Webm` / `Flac` / `Mp3` / `Opus` /
  `Vorbis` / `Wav` / `Aiff` / `Gif`。`Format::name()` を追加（CLI 見出し用）。
- `ScanOutcome` に完了状態を追加: `completion`（`ScanCompletion::Complete` / `Incomplete`）と
  `incomplete_reason`（`ScanIncompleteReason`）。既存画像形式は常に `Complete` です。
- `av_keys` を公開: `role_of` / `role_of_ignore_ascii_case` / `lookup` / `normalize_mdta_name` /
  `label_and_keyword`。役割は `AvKeyRole`（`Generation` / `Workflow` / `Ancillary` /
  `Unregistered`）。
- `AV_FALLBACK_UNPROVEN`（`"av-fallback-unproven"`）を公開。復旧・フォールバック経路で得た
  レコードの `detail` 先頭に付きます。利用側はラベルではなくこの値で判定してください。
- `#[non_exhaustive]` は付けていません。`Source` / `Format` を網羅 `match` しているコードは
  追加が必要です（コンパイルエラーで検出できます）。

### 3. CLI

- 見出しは既存の流儀に形式名を足しただけです（例: `=== MP4 File: <path> ===`、
  `=== FLAC File: <path> ===`）。引数は不変です。
- 未完のときだけ、当該ファイルの出力ブロック末尾に理由付きの1行を出します。

```text
(Scan incomplete: structure-unresolved)
```

  理由定数は `structure-unresolved` / `limit-reached` / `fallback-failed` です。終了コードは
  従来どおり 0（未完はエラーではありません）。既存画像形式ではこの行は出ません。

### 4. 上限（§6.4.0）

メタデータブロック1個 64 MB（XMP パケットのみ従来どおり 16 MB）、単一タグ値 64 MB、ブロック
あたりのタグ件数 4096、ファイルあたりのレコード総数 16384、入れ子の深さは ISOBMFF 16／EBML 16
（RIFF は入れ子コンテナを読まないため該当なし）、ヘッダ辿りの歩数 1,000,000、フォールバックの
候補試行 16 件、Ogg は走査バイト数 64 MB と連結後のパケット 64 MB。上限超過・打ち切りが起きた
場合は必ず未完を立てます。

## 互換性・注意（v2.3.0 からの差分）

**ライブラリ利用者向け**

- `Source` に10値、`Format` に12値を追加しました。網羅 `match` を持つコードは追加が必要です。
- `ScanOutcome` にフィールドが増えました。構造体リテラルで全フィールドを書いているコードは
  `..ScanOutcome::default()` などで補う必要があります。
- `Format` を返す判定に動画・音声・音楽・GIF が加わりました。従来「未対応形式」だった入力が
  形式付きで返ることがあります。

**CLI 利用者向け**

- 引数は不変です。
- 動画・音声・音楽・GIF の入力で、見出しの形式名と未完行が増えます。既存画像形式の出力は
  変わりません。

## 既知の制限

※ 本節のうち 2026-12-29 付の更新（Q5 裁定・実サンプルゴールデン・上限境界テスト）は
リリース後の追記であり、v3.0.0 だけでなく現行 3.0.1 にも適用されます。

- **実サンプル検証（2026-12-29 更新。本項はリリース後の追記で、現行 3.0.1 にも適用されます）**:
  ComfyUI core `SaveVideo`（MP4 / MOV / MKV / WebM）と `SaveAudioAdvanced`（MP3 / FLAC / Opus。
  Opus はストリーム側 OpusTags に格納）の実出力はゴールデンフィクスチャ
  （`tests/fixtures/real_samples_20261229/`）で固定済みです。実物未入手のため合成フィクスチャ
  のみで確認しているのは VHS の MP4（#9）、WAV セーバー実物（#14。WAV は 2026-12-29 の Q5 裁定で
  汎用タグのみ・P1 へ格下げ済み）、MooshieUI 形式の GIF（#15）です。
- **WAV は汎用タグのみ・P1 です（2026-12-29 の Q5 裁定。履歴としての経緯も記載）**。v3.0.0
  リリース時点では生成キーの実在確認を条件付きとしていましたが、ffmpeg 経路で生成キーが残らない
  こと（実測）・実サンプルに WAV がないこと・WAV セーバー実物が未入手で `id3 ` チャンク経由の
  生成キーを確認できなかったことから、仕様 Q5 は「汎用タグのみ・P1」へ格下げとなりました。
  抽出自体（`LIST INFO` / `bext` / `id3 ` チャンクを読む）は現行のままです。`id3 ` チャンク
  経路の実物が現れたら再判定します。
- **歩数予算の範囲**: EBML ヘッダの子走査（`detect`）は呼び出しごとに 1,000,000 要素の別枠上限
  （超過時はそれまでの DocType を採用）、Matroska のフォールバック候補検証と ISOBMFF の moov
  候補の子整合検証の歩数はファイル全体の歩数予算に課金し、上限到達時は候補探索を打ち切って
  `limit-reached` とします（TagName 走査は 64 バイトあたり 1 歩換算）。
- **上限の境界テストは主要な経路を固定しています**（2026-12-29 更新。本項も現行 3.0.1 に
  適用されます）。
  - ちょうど側: ブロック 64 MB（ISOBMFF meta / ilst、ID3 タグ全体（ヘッダ込み）、WAV bext）、
    単一タグ値 64 MB（ID3 圧縮フレームの宣言解凍後サイズと実解凍量）、タグ件数 4096
    （ISOBMFF ilst / keys、Matroska SimpleTag、RIFF INFO、Vorbis comment は vendor 込み 4097
    レコード）、レコード総数 16384（ISOBMFF / Matroska / FLAC / Ogg / RIFF。付随レコード込み）、
    入れ子の深さ（ISOBMFF は 15 trak＋meta で 16、EBML は SimpleTag 16 段）、ヘッダ歩数
    1,000,000（FLAC）、Ogg パケット 64 MB。
  - 超過側: 各ブロック上限の一部（ISOBMFF meta / ilst、ID3、WAV bext / INFO、Matroska Tags、
    Vorbis comment）、タグ件数・レコード総数、入れ子の深さ、ヘッダ歩数、フォールバック候補
    16 件、Ogg パケット（超過ストリームを打ち切り後続ストリームは保持）。
  - 未固定の範囲（主要経路の代表のみ列挙。網羅列挙ではありません）: バイトちょうど側は
    Matroska Tags・RIFF INFO・旧式 udta・Vorbis comment・GIF コメントでは未テスト、歩数ちょうど側は
    ISOBMFF / Matroska / RIFF / GIF では未テスト、後続保持は Matroska Tags 超過・RIFF INFO 超過・
    ID3 タグ超過・XMP パケット超過では未テストです。
    GIF のレコード総数上限はコメント件数上限（4096）のため到達せず、Vorbis comment の単一
    タグ値上限はブロック上限（64 MB）のため到達せず、RIFF の入れ子の深さ上限は LIST INFO の
    1段のみのため該当しません。
- **ID3v2 2.3 のタグ全体非同期化**では格納長フレームサイズの再同期を実装済みですが、復号長の
  第一歩行がタグ末尾までちょうど着地する飲み込み（前のフレームが次のフレームを飲み込む形）は
  証拠がなく救済せず、欠落しても未完が立たない既知の制限として残しています。
- **キー・detail 複製の上限と本文保持**: ID3 と ISOBMFF `ilst`、Matroska `Tags` では、
  レコードごとに複製する label/keyword と detail トークン（COMM の `desc=`、PRIV の `owner=`、
  freeform の `namespace=`、Matroska の `target-type=` 等）の総量を 64 MB に制限し、超過は
  `limit-reached` とします。ID3 は同一ファイル内の複数タグ・チャンク（RIFF/AIFF の複数 `id3 `
  チャンク、MP3 の先頭＋末尾、FLAC 前置）、ISOBMFF `ilst` は同一 `meta` 内、Matroska `Tags` は
  同一ファイル内で予算を共有します（複数 `meta` がある場合は `meta` ごとに 64 MB＋例外 1 件分で
  有界）。複製コストは区切り（`;`）・`sanitized`・`av-fallback-unproven` 印を含む実測長で、
  `namespace=` と `target-type=` はサニタイズ後長を算入します（mdta キー正規化は `keys` 項ごと、
  freeform は採用キー〔name 優先、空なら mean〕の正規化と mean 長を項ごと、`target-type` 長は
  `Targets` 要素ごとに 1 回だけ計算）。
  最初に生成する 1 レコードは例外として保持し、例外は存在レコードや複製コスト 0 のレコードでも
  消費します。複製コスト 0 は予算残 0 でも生成でき、棄却後も走査は続けます（解凍・復号の処理量は
  タグ長・件数・歩数上限で有界で、同一タグ内の理論上の最大は約1000フレーム×64 MB ≒ 約64 GiB規模）。本文（body）の保持総量はこの上限の対象外で、単一タグ値上限×
  件数上限の範囲で有界です。
- **C2PA** は引き続き未実装です（`Source::C2pa` は予約のみ）。
- **AVI** は対象外です（2026-12-07 の決定）。

## アップグレード

```toml
[dependencies]
fast_meta = { git = "https://github.com/wai55555/checkImageMetadata", tag = "v3.0.0" }
```

## 検証

- `cargo test`（既定の `zlib-ng` backend）と `cargo test --no-default-features --features portable-zlib`:
  いずれも全件成功
  - ライブラリ単体テストと統合テストの合計はリポジトリの `cargo test` 出力を参照
- 既存画像形式（PNG / JPEG / WebP）のゴールデン期待値は変更していません。新形式は新規ケースの
  追加のみです。
- 破損・切り詰め・未知バイトを含むフィクスチャで、panic しないことをテストで固定しています。

タグ: `v2.3.0` → **`v3.0.0`**
