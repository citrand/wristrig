# WristRig

[English README is available here](README.md)

**WristRig** は、**Rust** で開発され **MIT License** のもとで公開される、SteamVR 向けの手首装着型モジュラーオーバーレイ兼スキン切り替え対応ランチャーです。

物理的な腕時計のベゼルを模倣するのではなく、手首の周囲の空間を自由形状のモジュラー UI サーフェスとして扱い、シェード折りたたみ、テーマ切替、テレメトリ表示、非同期クイックアクションを提供します。

## 主な特徴

- **手首トラッキングと視線ヒステリシス**
  - 左右の手（`left` / `right`）、プリセット（`back_of_wrist` / `inner_wrist`）、および細かな `position_offset`・`rotation_offset` に対応。
  - オーバーレイの曲率（`curvature`）設定と透過 RGBA 描画に対応。
  - HMD 視線とオーバーレイ法線の角度によるヒステリシス（`show_angle_deg` / `hide_angle_deg`）とスムーズなフェード遷移により境界でのチラつきを防止。非表示時は省電力動作に遷移。
- **カスタマイズ可能な宣言的スキン切り替え（ネイティブ描画）**
  - WebView 不使用の超軽量ネイティブ描画（`tiny-skia` + `ab_glyph`、メモリ約 10〜20MB）と Direct3D 11 単一テクスチャ更新により、ちらつきゼロ・90Hz 即応を実現。
  - `skins/<skin-name>/skin.json` にパーツ配置（`card` / `text` / `bar` / `button` / `list`）、状態（`compact` / `expanded` 等）、テーマ色、`{widget_id.key}` バインディングを宣言するだけで自由に見た目を切り替え可能（ホットリロード対応）。
- **言語非依存の Widget プラグイン構造**
  - **本体標準プロバイダ**: OpenVR バッテリー (`vr.*`) とローカル時計 (`time.*`)。
  - **管理型 Widget（`widgets/<id>/widget.json`）**: Rust / Python / Node.js / Go など言語を問わず、WristRig 起動時に自動起動・自動終了。
  - **外部 Widget & 直接連携**: ローカル WebSocket（`42100`）、軽量 HTTP POST（`42101/api/widgets/<id>/state`）、オプションの UDP OSC 受信に対応。
- **VRChat AFK 回避 & 入力貫通防止**
  - `VROverlayInputMethod_None` + 自前 38° レイキャスト + 90Hz ポインター点により、SteamVR 標準レーザーによる VRChat の AFK 化を防止。
  - OpenVR `IVRInput` の 3 アクションセット優先度奪取により、クリック・スクロールのゲーム側への貫通を防止。
- **標準アクショントランスポート**
  - タイムアウト付き非同期実行＆状態フィードバック対応：**`osc`** / **`http`・`ws`** / **`launch`**（外部アプリ・`steam://...` URI）/ **`widget`** イベント。
- **オプションの外部通知互換機能**
  - 既存の VR 通知ツール（XSOverlay 互換プロトコル等）からの通知を受信できるクリーンルーム実装リスナーを搭載しています（WebSocket：デフォルトポート `42070` / `?client=` クエリ対応、Legacy UDP：デフォルトポート `42069`）。
  - 既存ツールとのポート競合を避けるため、両リスナーともデフォルトは無効になっており、`wristrig.json` で個別に有効化・ポート変更が可能です。

## はじめに

### 動作要件

- Rust ツールチェイン（Edition 2024 / `cargo`）
- SteamVR（実機 VR オーバーレイ実行時）

### ダウンロード

[Releases](https://github.com/citrand/wristrig/releases/latest) から、次のどちらかを選びます。展開して `wristrig.exe` を実行し、SteamVR の中で左手首の甲を見てください。

- `WristRig-v〇-full-windows-x64.zip` — **フルセット版**。キーボード、デスクトップ、メディア、通知、アラームの各アプリが入っていて、すぐに使えます。
- `WristRig-v〇-windows-x64.zip` — 通常版。本体とテーマだけが入っています。アプリは 設定 → カタログ から選んで入れます。

どちらも、あとからカタログでアプリやテーマを追加・更新できます。うまく表示されないときは、`%APPDATA%\WristRig\wristrig.log` に起動時の記録が残ります。

### クイックセットアップ

1. サンプル設定ファイルをコピーします：
   ```sh
   cp wristrig.example.json wristrig.json
   ```
2. `wristrig.json` を編集し、装着する手、視線角度、スキン・テーマ、アクション、互換リスナーの設定を調整します。
   配布版は `wristrig.json` を `%APPDATA%\WristRig` に置くため、新しいバージョンを別のフォルダーに展開しても設定は引き継がれます（実行ファイルの隣にある設定は、初回起動時に引き継ぎます）。設定や選んだテーマを読み込めない場合は、起動に失敗する代わりに、組み込みのセーフモードで起動します。
3. ビルドおよび動作確認を行います：
   ```sh
   cargo check
   cargo run
   ```

### ブラウザでの標準スキンプレビュー

SteamVR を起動しなくても、`skins/cyber-dock/layout.html` をモダンブラウザで直接開くだけで、`shade` / `watch` / `expanded` の状態切替、テーマ切替（`cyan` / `amber` / `magenta`）、アクション実行フィードバック、通知トーストの動作をプレビューできます。

## プロジェクト構成

```text
wristrig/
├── Cargo.toml
├── LICENSE
├── README.md
├── README.ja.md
├── wristrig.example.json
├── skins/
│   └── cyber-dock/          # 標準モジュラースキン（フローティングドック）
│       ├── skin.json
│       ├── layout.html
│       ├── style.css
│       └── script.js
└── src/
    ├── main.rs              # エントリポイント・非同期ランタイム構成
    ├── config.rs            # wristrig.json のスキーマ定義・読み込み
    ├── events.rs            # テレメトリ・アクション・通知の内部イベント型
    ├── vr/                  # 手首トラッキング・視線ヒステリシス・オーバーレイ基盤
    ├── actions/             # 非同期アクションディスパッチャ（OSC / HTTP・WS / Launch / Hotkey）
    ├── compat/
    │   └── notifications.rs # オプションの外部通知互換 WS/UDP リスナー
    └── skin/                # スキンマニフェスト読込・.wrskin 対応・ホットリロード・ブリッジ
```

## ドキュメント

- [スキン作成ガイド (docs/SKIN_GUIDE.md)](docs/SKIN_GUIDE.md) — 宣言的 `skin.json` のレイアウト・テーマ・データバインディング仕様
- [Widget 作成ガイド (docs/WIDGET_GUIDE.md)](docs/WIDGET_GUIDE.md) — 言語非依存の管理型 Widget（`widgets/<id>/`）および外部 Widget（WS / HTTP / OSC）の作成手順

## 謝辞・インスピレーション (Acknowledgments & Inspirations)

WristRig は、VR ユーティリティおよびソフトウェア UI の分野を切り拓いてきた先駆的なプロダクト群への敬意と着想のもと、ゼロから独立して開発されたオープンソースプロジェクトです。

- **XSOverlay** — VR 空間の手首に時計・バッテリー・通知を表示するという優れた体験と、コミュニティに根付いた通知エコシステムから着想を得ました。
- **Winamp** — ユーザーがスキンを通じてソフトウェアの見た目やレイアウトを自由にカスタマイズできる文化・思想に強く影響を受けています。
- **Visual Studio Code** — 拡張機能やテーマを統一的な設定・カタログから気軽に追加・切り替えできるアーキテクチャを参考にしました。
- **Android** — ホーム画面にアプリアイコンや Widget を自由に配置し、Web サイトをアプリのように扱える（PWA）直感的なランチャー体験から発想を得ています。

※ WristRig は独立した非公式のクリーンルーム実装であり、上記の各プロジェクト・企業とは一切の提携・推奨関係にありません。記載されている製品名・サービス名・商標は、それぞれの権利者に帰属します。

## 免責事項・クリーンルーム開発ポリシー

WristRig は独立したクリーンルーム実装のオープンソースプロジェクトです。サードパーティ製通知プロトコル（XSOverlay 互換の WebSocket / UDP ペイロード等）との互換機能は**非公式**であり、公開されているプロトコル仕様のみに基づいて実装されています。サードパーティのソースコード、プロプライエタリなアセット、商標・ロゴ等は一切含みません。記載された製品名・商標は各所有者に帰属します。

## ライセンス

[MIT License](LICENSE) のもとで公開されています。
