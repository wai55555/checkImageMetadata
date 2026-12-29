# checkImageMetadata 動画・音声対応 — Phase 0 実サンプル棚卸し表

仕様書: `~/workspace/checkImageMetadata-video-audio-spec.md`（§8 Phase 0）
作成: 2026-12-07。状態の凡例: **実測済**（実ファイル／実経路で確認）／**サンプル待ち**（ユーザー提供待ち。その Phase のゲート）／**合成のみ**（実物なし。合成フィクスチャで進める）／**文書確認**（公式文書等で格納形式を確認、実物なし）

**本書は 2026-12-07 時点の棚卸し記録**であり、後日の決定（Q5 裁定など）は該当行に日付付きで追記する。

計測手段: Muse 側 VM の ffmpeg 8.1.2 / ffprobe と Python の自前パーサ（atom ウォーク、ID3v2 フレーム列挙、RIFF チャンク列挙、Ogg/OpusTags 読み、FLAC ブロック読み）。ComfyUI の保存は PyAV＝ffmpeg ライブラリ経由のため、ffmpeg CLI のメタデータ挙動はその実測の代理になる（ただし MP4 のように muxer オプションで挙動が変わる箇所は、その旨を明記する）。

## 棚卸し表

| # | コンテナ × 書き手・経路 | 格納場所とキーの実測結果 | 状態 | ゲート |
|---|---|---|---|---|
| 1 | FLAC × ComfyUI 公式サンプル2件（ACE-Step / Stable Audio） | Vorbis comment に `prompt`（API形式 JSON）と `workflow` を両方で確認。ACE-Step 側に付随キー `encoder`（Lavf61.7.100）も同居 | **実測済** | Phase 3 の根拠は確保済み |
| 2 | FLAC × ffmpeg 経路（SaveAudioAdvanced 相当） | Vorbis comment に `prompt` / `workflow` / `encoder` | **実測済** | ― |
| 3 | Opus × ffmpeg 経路（SaveAudioAdvanced 相当） | OpusTags に `prompt` / `workflow` / `encoder` を確認。**注意: ffprobe の format_tags には出ない**（stream 側・表示経路の都合）。実測は Ogg ページの直接読みで行った。fast_meta の照合も ffprobe の表示だけに頼らないこと | **実測済** | Phase 4（Opus 分）の根拠あり |
| 4 | MP3 × ffmpeg 経路（SaveAudioAdvanced 相当） | ID3v2.4。自由キー（`prompt` / `workflow`）は **TXXX フレーム（description＝キー名）** に入る。既知キーは TIT2（title）/ TPE1（artist）/ TSSE（encoder）にマップ | **実測済** | Phase 4 の要件確定に使える（FR-AV-06 へ反映済み） |
| 5 | MP3 × SaveAudioAdvanced 実物（ユーザー環境） | 2026-12-29 の実サンプル（2026-12-29 実測）で ID3v2.4 の TXXX に `prompt` / `workflow`、TSSE に `encoder` を確認 | **実測済**（2026-12-29 実サンプル） | Phase 4 ゲート解消 |
| 6 | MP4 × ffmpeg CLI 既定 | 自由キー（`prompt` / `workflow`）は**書かれない**。ilst には ©too（encoder）と ©cmt（comment）だけ。mov muxer 既定では既知キーしか書かれない | **実測済** | ―（経路差の証拠） |
| 7 | MP4 × use_metadata_tags（PyAV / SaveVideo 相当） | mdta keys/ilst に入る。`keys` の各エントリは「名前空間（`mdta`）＋名前（`prompt` 等）」の構造で書かれる（当初の棚卸しで連結文字列と記したのは、ダンプ表示が両者を繋げて見えたため。2026-12-07 のレビューで訂正）。正規キーは名前側。完全修飾名（`com.apple.quicktime.*`）への leaf 正規化は別経路（QuickTime 系）への対応として残る | **実測済**（ffmpeg で再現） | ― |
| 8 | MP4 × ComfyUI SaveVideo 実物 | 2026-12-29 の実サンプル（2026-12-29 実測）で mdta の `keys`/`ilst` に `prompt` / `workflow`（＋`encoder`）を確認。extra_pnginfo の有無で workflow の有無が変わる | **実測済**（2026-12-29 実サンプル） | Phase 1 ゲート解消 |
| 9 | MP4 × VHS_VideoCombine 実物 | ffmpeg メタデータ経由とされるが実物未確認 | サンプル待ち | Phase 1 の範囲（#8 と同時でよい） |
| 10 | MP4 × InvokeAI | 公式文書で mdta キー（`invokeai_metadata` 等）を確認済み。実物なし | 文書確認 | 合成のみで進める（Q8 決定） |
| 11 | WebM / MKV × ffmpeg 経路 | Matroska Tags に **大文字** `PROMPT` / `WORKFLOW` / `ENCODER`。タグキーの照合は大文字小文字不問が前提になる | **実測済** | ― |
| 12 | WebM × SaveVideo / SaveWEBM 実物 | 2026-12-29 の実サンプル（2026-12-29 実測）で Matroska Tags に大文字の `PROMPT` / `WORKFLOW` / `ENCODER`（＋`DURATION`、Segment Info の `MuxingApp` / `WritingApp`）を確認 | **実測済**（2026-12-29 実サンプル） | Phase 2 ゲート解消 |
| 13 | WAV × ffmpeg 経路 | **`prompt` は書かれない**（落ちる）。LIST INFO に INAM（title）と ISFT（encoder）のみ。bext なし、id3 チャンクなし。さらにこの ffmpeg（8.1.2）の WAV muxer には `write_id3` オプション自体が存在しない（オプション一覧で確認）＝ffmpeg 経路では ID3 チャンク WAV は生まれない | **実測済** | Q5 格下げ裁定（2026-12-29）の根拠 |
| 14 | WAV × ユーザー側 WAV セーバー実物（1hew 等） | #13 と違う書き手なら結果が変わり得るため、最終判定はこの1件で | サンプル待ち（WAV は 2026-12-29 の Q5 裁定で汎用タグのみ・P1 へ格下げ済み。実物は未入手） | **Q5 裁定済み（2026-12-29） / 実物が出たら再判定** |
| 15 | GIF × MooshieUI 形式（Comment Extension に SwarmUI 形式 JSON） | 書き手の検証表（文書）＋同形式の合成 GIF を自作し、ブロック／サブブロック辿りでペイロードが読めることを実証済み | 合成のみ | Phase 6 は合成で進行可。実物はあれば差し替え |
| 16 | 負例 × 素の ffmpeg MP4（メタデータ指定なし） | `prompt` 等のキーは存在しないことを確認（本日の plain.mp4） | **実測済** | ― |
| 17 | 負例 × スマホ MOV、通常の音楽 MP3 / FLAC | 手元の実ファイルがあれば。無ければ合成＋#16 で代替 | サンプル待ち（任意） | ゲートにはしない |
| 18 | Suno / Udio 公式ダウンロード | ユーザーが使っていなければ無し（Q8 決定） | 対象外（条件付き） | ― |
| 19 | Ogg Vorbis × ffmpeg 経路 | コメントヘッダに `prompt` / `workflow` / `encoder` を確認。vendor 文字列は `Lavf62.12.102`（エンコーダ同定情報そのもの → レコード化対象。仕様 §6.4.3 へ反映済み） | **実測済** | Phase 4（Vorbis 分）の根拠あり |
| 20 | M4A × ffmpeg 経路 | major brand `M4A ` を確認。CLI 既定では MP4 と同じく自由キーは落ち、title / encoder のみ書かれる（`use_metadata_tags` 相当では mdta に入る。#6/#7 と同じ経路差） | **実測済** | Phase 1 の範囲（ISOBMFF 共用） |

## 棚卸しから仕様へ戻した事項

- MP3 の自由キーは TXXX（description＝キー名）に入る → FR-AV-06 に明記（仕様書へ反映済み）
- Matroska Tags のキーは大文字で書かれる経路がある → キー照合の大文字小文字不問を Matroska にも適用（FR-AV-02 の正規化規則へ。仕様書へ反映済み）
- MP4 の mdta キーは `keys` の「名前空間＋名前」構造で書かれる → 正規化（名前側を取る＋完全修飾名の leaf 化）を FR-AV-02 に明記済み
- Opus は ffprobe の format_tags に出ない → 実サンプル照合の手段は「ffprobe 表示」ではなく構造の直接読みも併用する（§7 テスト方針の注記として仕様書へ反映済み）
- WAV は ffmpeg 経路では生成キーが残らない（#13）→ Q5 の格下げ判定は #14 の実物1件で最終決定する（2026-12-29: #14 実物未入手のまま「汎用タグのみ・P1」へ格下げ裁定。`id3 ` チャンク経路の実物が現れたら再判定）
