# hornet2

[![Rust CI](https://github.com/hornet-test/hornet2/actions/workflows/rust.yml/badge.svg)](https://github.com/hornet-test/hornet2/actions/workflows/rust.yml)
[![codecov](https://codecov.io/gh/hornet-test/hornet2/graph/badge.svg?token=ZQGM9L3JNE)](https://codecov.io/gh/hornet-test/hornet2)

**Arazzo ワークフローを、そのまま API テストと負荷試験にする Rust 製の単一バイナリ。**

> 2027 年に向けて作り直し中です。以前の Web UI・エディタ・k6 変換は
> `v0.1-legacy` タグに残しています。

## 目指すもの

| | 内容 | 予定 |
| --- | --- | --- |
| 実行 | `hornet run` で Arazzo を実行し、JSON・JUnit・HAR で結果を出す | M1（v0.2） |
| キャプチャから生成 | HAR や記録プロキシの通信から、ステップ間のデータ依存まで推定した Arazzo を作る | M2 |
| 負荷試験 | 同じ Arazzo を `hornet load` で VU 数・RPS を指定して流す | M3 |
| トレース連携 | `traceparent` を付けて送り、失敗したステップからバックエンドのトレースへ飛ぶ | M4 |

機能テストだけなら [Redocly Respect](https://redocly.com/docs/cli/commands/respect) で十分です。
hornet2 は Respect で動く Arazzo をそのまま受け付け、その先の「キャプチャ」「負荷」「観測」を担います。

## いま使えるもの

```bash
cargo install --path crates/hornet-cli
hornet validate my-workflows.arazzo.yaml
hornet validate --format json --strict *.arazzo.yaml
hornet run my-workflows.arazzo.yaml -i username=alice -i 'tags=["a"]'
hornet run my-workflows.arazzo.yaml -w login --base-url http://localhost:8080 --format json
hornet run my-workflows.arazzo.yaml --format junit > report.xml
```

`hornet validate` は Arazzo 1.0.x / 1.1.x の文書を検査します。

- 必須項目、ID の重複、ステップの呼び出し先（operationId / operationPath / workflowId）
- `goto`・`retry`・`end` の飛び先、`dependsOn`、`components` への参照
- すべての実行時式（`$steps.login.outputs.token`、`{$inputs.id}` の埋め込みなど）と、それが指すステップ・出力・入力の存在
- フィールド名の打ち間違い（`x-` で始まらない未知のフィールド）

`hornet run` はワークフローの HTTP ステップを順に実行します（M1 の途中段階）。

- OpenAPI の operationId / operationPath を解決し、パラメーター・リクエストボディを実行時式で組み立てて送信
- successCriteria（simple / regex / jsonpath）を評価し、ステップとワークフローの outputs を計算
- successCriteria がないステップは、ステータスコードが OpenAPI の responses に宣言されていれば成功（Respect と同じ。宣言がなければ 2xx）
- Redocly Respect の `x-security`（apiKey・basic・bearer、トークンを渡す oauth2 / openIdConnect）と `x-operation` に対応
- 終了コードは 0 = すべて成功、1 = 失敗あり、2 = ファイルやソースが使えない
- onSuccess / onFailure（goto・retry・end）と、workflowId を呼ぶステップ（ネストしたワークフロー）に対応
- `--format junit` で JUnit XML を出力（ワークフローごとに testsuite、ステップごとに testcase）。HAR 出力はこれから

検査項目ごとのテストケースは [conformance/](conformance/) にあります。

## GitHub Actions で使う

リポジトリのルートが composite action になっているので、別のリポジトリから
`uses: hornet-test/hornet2@main` で `hornet run` を実行できます。
リリースはまだないため、バージョンタグではなく `@main` を指定します。

```yaml
- uses: actions/checkout@v4
- uses: hornet-test/hornet2@main
  with:
    file: workflows/petstore.arazzo.yaml
    workflows: |
      get-pet
    inputs: |
      id=1
      tags=["a", "b"]
    base-url: http://localhost:8080
    junit: report.xml
```

初回はアクションのチェックアウトから `cargo install --locked` で hornet を
ソースからビルドします（Linux / macOS 対応）。ビルドしたバイナリは
`actions/cache` に保存され、OS・アーキテクチャ・ビルドに影響するソースの
ハッシュが変わらない限り再利用されます。

| 入力 | 必須 | 内容 |
| --- | --- | --- |
| `file` | はい | 実行する Arazzo ファイル |
| `workflows` | | 実行する workflowId。1 行に 1 つ。省略すると全ワークフロー |
| `inputs` | | ワークフロー入力。1 行に 1 つ `name=value`（値に空白や `=` を含められます） |
| `base-url` | | すべてのリクエストの送り先 URL |
| `junit` | | JUnit XML の出力先 |

CLI でも `hornet run my-workflows.arazzo.yaml --junit report.xml` のように
`--junit` を指定すると、標準出力の形式（テキスト、`--format json`、
`--format junit`）はそのままに、指定したファイルへ JUnit XML を書き出します。
ワークフローが失敗してもファイルは書き出され、終了コードは 0 / 1 のままです。
ファイルを書けないときはエラーを stderr に出して終了コード 2 で終わります。
1 回の実行でログとレポートの両方が得られます。

## 開発

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## License

[MPL-2.0](LICENSE)
