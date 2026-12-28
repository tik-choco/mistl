# 更新の二重署名の検証記録（2026-12-28）

使い捨ての鍵で、リリースの署名から更新の受理と拒否までを通した記録。正式鍵は使っていない。手順は[Release signing](release-signing.md)。

## 対象と結果

対象のコミットは`ac8b350c8897f894580aeb09cae6ed399d14426e`（実行時のdevelopの先端）。未コミットの変更がない状態で、コマンドをそのまま順に実行した。実行の後もコミットは同じで、変更もなかった。

| コマンド | 開始と終了（日本時間） | 終了コード | 件数 |
| --- | --- | ---: | --- |
| `just test-release-signing --updater` | 14:21:52〜14:22:34 | 0 | 81件中81件が想定どおり |
| `just ci` | 14:22:34〜14:24:39 | 0 | 合格2,862件、失敗0件、対象外13件 |

ビルド済みの成果物が残る作業ディレクトリで実行したので、時間は最初からのビルドより短い。

件ごとの結果は[signing.txt](release-signing-check-2026-12-28/signing.txt)と[ci.txt](release-signing-check-2026-12-28/ci.txt)。出力から結果の行だけを抜き出し、`ci.txt`では実行ファイルの場所を省いた。

`just ci`で対象外の13件は、`#[ignore]`の付いた試験。外部のファイルや実機が要るもの、測定用のもの、別の試験から呼ばれる補助が入る。そのうち`offered_releases`は、`just test-release-signing --updater`が実行している。

環境はUbuntu 26.04.1（x86_64）、rustc 1.100.1、OpenSSL 3.5.5、minisign 0.12。依存は`mistlib`が`8ec9705a54f309ed1b288baccd35bb502f7029bd`、`mistlib-consensus`が`a80f80b22de5466387fd9f93e63a3e793ff2f456`。

## GitHub Actions

同じコミットの[実行52230152134](https://github.com/tik-choco/mistl/actions/runs/52230152134)は成功した。Windows x86_64とLinux x86_64のビルドジョブ（全体の試験を含む）と、`--updater`なしの署名試験（70件中70件が想定どおり）が通っている。公開鍵は未設定なので、鍵を埋め込んだビルドは通っていない。

## 確かめていないこと

- 正式鍵での署名と公開
- GitHubからの実際のダウンロードと、実行ファイルの置き換え
- macOSでの公開鍵の埋め込み

## もう一度確かめる

minisignとOpenSSL 3.5以上が要る。

```sh
git switch --detach ac8b350c8897f894580aeb09cae6ed399d14426e
just test-release-signing --updater; echo "exit $?"
just ci; echo "exit $?"
```

2つは同時に実行しない。同じ場所に、違う鍵を埋め込んだ試験プログラムを作るため。
