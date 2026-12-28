# 実サンプル由来ゴールデンフィクスチャ（2026-12-29 生成）

ComfyUI core ノードの実出力をそのままコピーしたフィクスチャ。内容は変更していません。

## 生成条件

- 生成環境: ComfyUI 0.46.0（core ノードのみ使用）
- 動画: `SaveVideo`（format: mp4 / mov / mkv / webm）
- 音声: `SaveAudioAdvanced`（format: mp3 / flac / opus）
- エンコーダ / mux: ffmpeg Libavformat `Lavf63.1.102`
- 入力: 空入力の最小ワークフロー（動画は `EmptyImage`→`CreateVideo`→`SaveVideo`、
  音声は `EmptyAudio`→`SaveAudioAdvanced`）。自由記述のプロンプト文字列は含みません。
- `golden_*` 7 件: `extra_pnginfo` あり（prompt と workflow の両方を保持）
- `realsample_*` 2 件: `extra_pnginfo` なし（prompt のみ。mp4 と opus を代表として収録）
- Opus: ストリーム側の `OpusTags` にコメントが入ります（`golden_*` は prompt と workflow、
  `realsample_*` は prompt のみ）。

## 内容とハッシュ

サイズと CRC32 は `tests/real_samples.rs` で自動検証します。SHA-256 は手動照合用の参考値で、テストでは検証しません。

| ファイル | 内容 | サイズ | CRC32 | SHA-256（手動照合用） |
|---|---|---|---|---|
| `golden_SaveVideo_mp4_00001_.mp4` | SaveVideo mp4（prompt/workflow/encoder、mdta keys/ilst） | 2526 | 0x16e15cc0 | `b2f7e660f98dfef19357dbcd4d9fcb16f017dc4c890c4b3a72adac890eee595f` |
| `golden_SaveVideo_mov_00001_.mov` | SaveVideo mov（同上） | 2615 | 0xf29ef5b4 | `25ce4ff46f2393375453a8d8f766c28fb70ffbdff1a8de1999cb630006a8e130` |
| `golden_SaveVideo_mkv_00001_.mkv` | SaveVideo mkv（Matroska Tags 大文字キー＋Segment Info） | 2166 | 0x186396ba | `a327cf690f725c882f14c74bf9409c3362d9eb735e76dd95235d56828727a1e6` |
| `golden_SaveVideo_webm_00001_.webm` | SaveVideo webm（同上） | 1410 | 0x880fe748 | `867cb63f3dcdc64b0eee0f1a5791351ff28296989288c460ab6f1a20cf5b4237` |
| `golden_SaveAudioAdvanced_mp3_00001.mp3` | SaveAudioAdvanced mp3（ID3v2.4 TXXX＋TSSE） | 3082 | 0x665ee2db | `7727349f4d6a33c96de7b5350142ce4d0160d1f1add2ecc0a406379385ef70a2` |
| `golden_SaveAudioAdvanced_flac_00001.flac` | SaveAudioAdvanced flac（Vorbis comment＋vendor） | 8944 | 0x4afbf787 | `b160fc79b3e30de46616044eb42571a698ab9b5fb3bfd62643129170c72e3d06` |
| `golden_SaveAudioAdvanced_opus_00001.opus` | SaveAudioAdvanced opus（OpusTags に prompt/workflow/encoder） | 898 | 0x711d5262 | `f45d8e65fc5c4fb3f338dd270a63319c68bbe192000aae1a5dd27618d2a3bdf6` |
| `realsample_SaveVideo_mp4_00001_.mp4` | SaveVideo mp4（prompt のみ、extra_pnginfo なし） | 2082 | 0x59058885 | `c07c2d903497e0dca0eb21e48fc879667f118e5a16ab384e94d3ed08389e2fb0` |
| `realsample_SaveAudioAdvanced_opus_00001.opus` | SaveAudioAdvanced opus（prompt のみ、extra_pnginfo なし） | 544 | 0xe8b445f1 | `4287afa0fd962f3d12a03a3f3727d9ecb0fe8be4fb5e3cf0db6a2e26cf45ad28` |

テストは `tests/real_samples.rs`。本文（prompt/workflow の JSON）はテストに引用せず、
形式・Source・レコード数・キー順・ラベル・detail・JSON グラフ構造だけを固定します。
