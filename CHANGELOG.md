# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

## [0.18.6] - 2026-12-10

### Fixed

- 2026 年 11 月下旬以降の OpenCode の会話で、アシスタントの発言（本文とツール呼び出し）が索引に入らず、検索できなかった。OpenCode が発言の中身を、メッセージ本体の `content[]` ではなく `session_part` テーブルに保存するようになったため。`content[]` が空のときは `session_part` から読むようにした
  - 既存の OpenCode の会話は、次の `index --all`（1 日 1 回の定期の全量索引を含む）で読み直す。直近 1 日分は通常のバックグラウンド索引で直る
  - どの版の読み取りで索引したかを `conversations.extractor_version` に記録し、古い値の会話を読み直す。古い版のバイナリが索引し直した会話はこの列が空になるので、この版が次に見たときに読み直す
  - 発言の一部（パーツ）だけが後から更新された会話も、読み直しの対象にする
  - 1 回の索引で読み直した OpenCode の会話について、次のどれかに当たると警告を出す。保存形式がまた変わったときに気づけるようにするため
    - アシスタントの発言が 20 件以上あり、その過半数が空
    - アシスタントの発言が 20 件以上あるのに、本文（ツール呼び出し以外）が 1 件もない
    - ユーザーの発言が 3 件以上あるのに、アシスタントの発言が 1 件もない
  - 警告は `--quiet` でも出る。バックグラウンド索引では `~/.conversation-search/background-index.log` に残り、`status` にも表示される

## [0.18.5] - 2026-11-30

### Fixed

- OpenCode の Claude Agent プロバイダーが残す Claude Code transcript（`entrypoint: "opencode"`）を索引していた。同じ会話が OpenCode のセッションと Claude Code のセッションとして二重に検索され、`resume` も別のハーネスを案内していた。`entrypoint` が `opencode` の transcript は索引せず、以前の版が索引した重複行は削除する
  - 既存の重複は `index --all --force` で消える。通常の増分索引は変更のあったファイルだけを見るため、`--force` が要る。同期状態を記録済みのファイルを再評価する経路は `--force` だけ
  - `entrypoint` は最初の非空値を使う。`sdk-ts` で始まり途中から `opencode` になるファイルは、本物の Claude Agent セッションとして残す（手元の90件のうち1件がこれに当たる）
  - 削除しても DB ファイルのサイズは減らない。空きページは今後の索引で再利用される

## [0.18.4] - 2026-11-19

### Fixed

- Codex が圧縮した rollout（`.jsonl.zst`）を索引していなかった。Codex は7日以上更新のない rollout を `.jsonl.zst` に置き換えるため、圧縮後のセッションは `index --all` でも新しく入らなかった。`.jsonl.zst` も展開して読むようにした
  - 既に圧縮されたセッションは、`index --all`（定期の全量索引を含む）で入る。バックグラウンド索引（`--days 1`）は7日以上前のファイルを見ないため、これだけでは入らない。0.18.2 の再索引（マイグレーション 17）が届かなかった圧縮済みセッションも、ここで user 発言が入る
  - 圧縮・展開されただけのセッションは読み直さない（同期状態は `.zst` を外したパスで持つ）。そのため `conversation_file` は、最後に読んだときの `.jsonl` / `.jsonl.zst` のどちらかのパスを指したままになることがある
  - `.jsonl` と `.jsonl.zst` が両方あるとき（Codex の圧縮・展開の途中や、それが中断したとき）は、Codex と同じく `.jsonl` を読む
  - 一覧を取ってから読むまでの間に Codex がファイルを差し替えた場合は、エラーにせず次回に回す
- 索引した時点で git リポジトリでなかったプロジェクトの会話は、後から `git init` しても `repo_root` が NULL のままだった（0.18.3 で直したのは、これから索引する会話だけ）。`index --all`（1 日 1 回の定期の全量索引を含む）で、Claude Code・Codex・OpenCode の該当する会話の `repo_root` を解決し直して埋めるようにした。git は未解決のパスごとに 1 回だけ起動する。すでに `repo_root` が入っている会話は書き換えない

## [0.18.3] - 2026-11-17

### Fixed

- 複数語の検索（`--group-by-session` なし）で、全語一致の行が上位から漏れることがあった。表示順は全語一致を部分一致より上に置くが、候補の打ち切りは集めた行数だけを見ていた。そのため bm25 上位 500 件で部分一致が `--limit` 件そろうと、それより後ろの全語一致を取得せずに返していた。打ち切りは全語一致が `--limit` 件そろった時点にした。全語一致が少ないクエリは候補を最後まで読むので、`--group-by-session` と同程度まで遅くなる
- タイトルだけが一致するセッションが、検索結果から消えることがあった。タイトル一致は新しい順に `--limit` 件取ってから、本文でヒット済みのセッションを除いていた。直近のタイトル一致がすべてヒット済みだと、古いタイトル一致が枠に入らなかった。除外を先に行うようにした
- 検索・`list`・`status` などで SQLite が行の読み出し中に失敗すると、その時点までの結果をエラーなしで返していた（警告は既定のログレベルでは表示されない）。エラーとして返すようにした
- `status` の `by_source` で、source 未設定の会話が `claude_code` と別の行に分かれていた。1行にまとめるようにした
- 検索時の FTS 自動再構築を削除した。検索経路では `fts5: missing row` が起きず、一度も発動していなかった。索引の破損は従来どおり `status` で検出し、`prune-observer` で直す
- 日付フィルタがローカル時刻のまま UTC のタイムスタンプと比較されていた。索引は UTC（`...Z`）で保存しているのに、`--days` の起点も `--date` / `--since` / `--until` の 0:00 もローカルの壁時計時刻で文字列化していたため、JST では `--days 1` が直近 15 時間しか拾わず、`--date today` は 9:00〜翌 9:00 を見ていた。日付はローカルの暦日として解釈し、境界を UTC に変換してから比較する。DST で 0:00 が存在しない日はエラーにする
- 日付演算のオーバーフローで panic していた。`--days 100000000` や `--date +262142-12-31` / `--until +262142-12-31` で落ちていたのを、範囲外はエラーで返すようにした。`--days` は `init` / `index` / `search` / `list` で 0〜9999（`index --all` が内部で使う値）に制限し、インデクサ側の同種の panic もまとめて防ぐ。日付の年は 0001〜9999 に制限する（5 桁の年は文字列比較で全件にマッチしてしまうため）
- OpenCode・Codex の再索引が途中で失敗すると、そのセッションの古いメッセージだけが消えたまま確定していた。再索引は先に古い行を消すが、トランザクションが実行全体で1つだったため、失敗しても最後の COMMIT で削除だけが残った。セッション（Codex はファイル）ごとにトランザクションを張り、失敗したら元に戻すようにした
  - OpenCode の同期カーソル（`days_back` なしの実行で使う）は、失敗したセッションより手前に留める。次回そのセッションを取り直す
  - 既に消えたセッションは、`index --all`（定期の全量索引を含む）で元に戻る。必要な対応はない
- Codex の `--days` が、セッション開始日の `sessions/YYYY/MM/DD` ディレクトリで絞っていた。古いセッションを再開すると元の rollout に追記されるため、`--all` まで新しいメッセージが入らなかった。Claude Code と同じくファイルの mtime で絞る（直近 d×24 時間）
- Codex で mtime を読めないファイルを `0.0` として同期状態に記録し、以後ずっと skip していた。記録せずに次回また試す
- OpenCode の読めない行・壊れた JSON を黙って捨てていた。件数を `--quiet` でも stderr に出す。OpenCode DB を開けないときも黙って 0 件にせず、エラーにする
- OpenCode DB のパスを URI に埋め込んで開いていたため、`?` `#` `%` を含むパスでは別のファイルを開いていた。パスをそのまま渡す
- OpenCode の `root_message_uuid` / `leaf_message_uuid` が、本文が空で索引しなかったメッセージを指すことがあった。索引したメッセージの先頭と末尾を使う。再索引で索引できるメッセージが0件になったセッションは、conversations の行も消す
- Claude Code の transcript に同じ uuid の行が複数あると、深さ計算が止まらないことがあった（親が違う重複行で閉路ができると無限ループ、親が同じだとキューが段ごとに倍増）。生 transcript から木を作る `tree` などの経路も、同じ閉路で無限に再帰していた。パース時に uuid の重複行を除き（最初の行を残す。索引の `INSERT OR IGNORE` と同じ）、深さ計算にも訪問済みの判定を足した
- メッセージが 0 件の transcript、summarizer の会話、session_id の無い transcript を索引しないとき、同期状態を記録していなかった。そのため毎回フルパースされ、`status` にも「未索引」として残り続けていた。observer の会話と同じく、処理済みとして mtime を記録するようにした
- `repo_root_cache` に「git リポジトリではない」（NULL）がキャッシュされると、後で `git init` してもそのパスの repo_root が解決されなかった。Codex / OpenCode は NULL を書き込み、Claude Code はキャッシュの NULL をそのまま返していた。解決処理を 1 つにまとめ、見つかった repo_root だけをキャッシュし、既存の NULL 行はキャッシュ無しとして扱うようにした。すでに索引済みの会話の `repo_root` は書き換えない
- バックグラウンド索引が同時に起動すると、マイグレーションが二重に走ることがあった。負けた側は `ALTER TABLE ... ADD COLUMN` が "duplicate column name" で失敗し、Custom マイグレーション（同期カーソルのクリアなど）は二度実行された。各マイグレーションを IMMEDIATE トランザクションで実行し、その中で適用済みかを確認し直すようにした。Custom マイグレーションの本体と `schema_version` への記録も同じトランザクションに入れたので、途中で落ちても再実行で中途半端な状態にならない
- マイグレーション 15 / 17 の「バックフィル不要」判定が、同期テーブルの読み取り失敗（SQLITE_BUSY など）を「空」として扱っていた。この判定が真になると適用済みとして記録されるため、一時的なロック競合でバックフィルが永久にスキップされうる。失敗はエラーとして返すようにした。同期カーソルのクリアも、テーブルの存在確認に失敗したときは何も消さずに成功扱いしていたので、同様にエラーにした
- 読み取り専用で索引 DB を開くとき、パスを `file:...?mode=ro` の URI に埋め込んでいた。パスに `#` `?` `%` が含まれると別のファイルを開いて失敗する。URI をやめ、`SQLITE_OPEN_READ_ONLY` フラグだけで開くようにした
- `resume` が OpenCode / Codex のセッションにも `claude --resume oc:…` を出していた。`resume-spec` と同じく source で分岐し、stdout には何も出さず、理由を stderr に出して exit 1 で終わる。conversations 行が無く messages だけが残っている場合も、`oc:` / `codex:` の接頭辞から source を判定する。project path が無いときの文言も「Message not found」から「No project path recorded」に直した
- `preview` で未インデックスのセッションを指定すると、`tree` なら読めるのに「not found」で終わっていた。見つからないときは `tree` と同じくその場でインデックスし、解決をやり直す。`--json` では、そのインデックス結果の木を切り詰めずに全文出したうえで exit 1 していたが、失敗時は本文を含まないエラー用 JSON だけを返すようにした
- メッセージ UUID からセッションを引く処理が、DB のロック・破損・スキーマ不一致まで「Conversation X not found」にしていた。該当行が無い場合だけを not found とし、それ以外のエラーはそのまま返す
- `preview` の `Messages:` 行が `91-120/120` のような末尾範囲を表示していたが、ツール出力や rewind で外れた枝を除いた後の件数から計算しており、実際に表示した範囲と合わなかった。`30/120 (returned/total)` の形に変えた

## [0.18.2] - 2026-11-05

### Fixed

- Codex の user 発言が索引に入らなかった。paginated rollout は user 発言を `event_msg/item_completed` の `item.type=UserMessage` に書くが、インデクサは legacy の `event_msg/user_message` しか読んでおらず、`response_item` の user は注入コンテキストとして捨てていた。`item_completed` を第一候補にし、無い場合だけ `response_item` の user を使う（AGENTS.md や environment_context などの注入ブロックは除外）。既存セッションを再索引するため、マイグレーション 17 で `codex_sync_state` をクリアする。Codex のタイトルも `Untitled` ではなく最初の実プロンプトになる

- `status` and the search-time warning no longer report claude-mem observer transcripts as
  "not indexed". The on-disk count now walks the same profile directories as the indexer
  (`~/.claude*/projects` and `CONVERSATION_SEARCH_EXTRA_DIRS`) and skips the observer
  directory the indexer skips, so the warning shows only files a full index would pick up.

## [0.18.1] - 2026-10-08

### Added

- 使っていたモデルを記録・表示するようにした。Claude Code は assistant メッセージの `message.model`、OpenCode は `data.model`（`providerID/id` 形式）、Codex は `turn_context` の `model` を `messages.model` に保存し、セッション単位の異なり一覧を `conversations.model`（初出順カンマ区切り）に持つ。`search` / `list` / `tree` / `context` / `preview` の人間向け出力に `Model:` 行（tree はノード末尾にも `(model)`）を足し、`--json` には `model`（search は `conversation_model` も、resume-spec も `model`）を足した。既存フィールドは不変。マイグレーション 11-14 で列と索引を追加し、15 で同期カーソルをクリアして次回 index 時に全量再パースで埋める（Claude Code は NULL の行だけ inplace 更新、OpenCode/Codex はセッション再挿入）。`<synthetic>` はモデルではないので NULL のまま

- rewind/retry で分岐した旧枝を現行パスと区別するようにした。Claude Code の `last-prompt` 行の最終 `leafUuid` を `conversations.leaf_message_uuid` に保存し（旧形式の先頭行 `summary` も継続対応、空値は無視）、leaf から遡れない枝を `is_abandoned: true` で保持する。`tree` は該当ノードに `[rewound]` と警告文、`preview` は現行パスの末尾だけ返し（隠した分を警告に明記）、`search`（`--group-by-session` 含む）は既定で全件＋`is_abandoned` 付与、`--active-only` で破棄枝を除外できる。leaf 不明時（旧索引・非Claude等）は誤判定を避けて何も付けない。既存 DB の NULL leaf は mtime スキップ時に軽量スキャンで徐々に埋める（`--force` 不要）

- 索引DBが自分より新しい書き込み側の版を要求しているとき（`PRAGMA user_version`）、黙って失敗せず、plugin／wrapper の更新を促すエラーで止まるようにした。後方互換なマイグレーションでは止めない。0.18.0 以前のバイナリにはこの検査がない
- バックグラウンド索引の stderr を `~/.conversation-search/background-index.log` に追記するようにした（64KB を超えたら作り直す）。直近の実行が失敗していれば `status` に出す。`index --quiet` でもファイル単位の索引エラーを表示する。0.18.0 以前が起動したバックグラウンド索引の失敗は、従来どおりどこにも残らない

### Fixed

- 0.17.0 以前と索引DBを共有していると、0.18.0 が移行したDBへの旧版の書き込みがすべて `no such function: bigram_analyze` で失敗し、最近の会話が検索に出なくなっていた。hook はバックグラウンドで stderr を捨てるため、失敗は表に出ていなかった。FTS 同期トリガーを SQL だけにし、bigram 化は待ち行列（`message_bigram_pending`）に積んで、新版の `index` の終わりにまとめて処理するようにした（マイグレーション 16）。旧版の書き込みは成功し、その行は次に新版の index が走るまで 2 文字検索に出ないだけになる。`model` 列だけの UPDATE では FTS を作り直さないようにした
  - 必要な対応: なし。新版で一度 index が走れば、失敗していた会話は次の索引で取り込まれる（Claude Code・Codex は失敗分の同期状態を記録していない。OpenCode は定期の全量索引が拾う）
  - マイグレーション 10 より前に索引した行の bigram は、従来どおり `backfill-bigram` で埋める
  - 0.18.0 に戻しても書き込みは成功する。ただし待ち行列は処理されないので、その間に書いた行は 2 文字検索に出ない（0.18.0 の `backfill-bigram` で埋まる）
  - 旧版の `prune-observer` がトリガーを古い形に戻しても、新版の次の index で直す

## [0.18.0] - 2026-10-04

### Added

- 2文字クエリ（`mo`、`失敗`等）がFTSランキングに載るようになった。Rust側のbigram解析（CJKラン→重なりbigram、ASCII→単語＋prefix）を`unicode61`の別FTS表（`message_content_bigram_fts`）に索引し、既存trigram表と併用する。新規依存・SQLite拡張なし（`rusqlite`の`functions`フィーチャで登録するスカラー関数＋トリガで同期）。混合クエリはtrigram bm25＋bigram絞り込み、全語短語はbigram bm25で順序付けし、二表のスコア加算はしない。1文字・絵文字のみ等のクエリは従来どおりLIKEフォールバック
- `backfill-bigram`サブコマンドを追加した。マイグレーション10以前に索引された行のbigramエントリを埋める（冪等・再実行可、`--dry-run`あり）。`index --all --force`では埋まらない（既存行を書き換えないため）。初回アップグレード後に1回実行すること

- `search` / `list --json` の各行に `project_exists`（起動ディレクトリの有無。`project_path: null` では `null`）と `project_basename`（末尾1段。worktree の見分け用）を追加した。`resume-spec` / `preview` の JSON にも `project_basename` を足し、人間向け `list` / `search` / `preview` 表示では存在しないディレクトリに `(missing)` を付ける。既存フィールドは不変
- `search` / `list` に `--exclude-project STR` / `--exclude-repo STR`（部分一致除外。繰り返し指定で OR。定型ノイズ除け例: `--exclude-project observer --exclude-project /tmp`）と `--here`（起動ディレクトリがカレント配下のみ。セパレータ境界の prefix 一致）を追加した。`list` には `search` と同じ完全一致の `--project` も足した。除外・`--here` で減った分は LIMIT を伸ばして追い fetch するので `--limit N` は生存 N 件まで埋まり、`.truncated` は生存行基準で再計算される
- `preview` サブコマンドを追加した。`SESSION_ID` の末尾 N 件（既定 30、`--messages`）を read-only で覗く。`tree --flat --no-tools --content --json` と同一エンベロープに `query` / `matches`（返却 N 件内で `--query` フレーズを含む `message_uuid` 一覧）/ `project_exists` / `project_basename` を足すだけなので、既存の `tree` 読み手はそのまま読める。人間向け出力は `Project:` / `Messages:` / `Range:` のプレーンヘッダ＋本文で、`--query` は単一フレーズの ASCII 大文字小文字無視ハイライト（件数は変えない、`--json` に ANSI は混ぜない）。`pick` の fzf プレビューも `tree | jq` インラインから `preview {1} --messages 12 --content-chars 150` 呼び出しに置き換えた
- `resume-spec` サブコマンドを追加した。`SESSION_ID` を渡すと起動せずに resume 対象の実行スペック（`source` / `session_id` / `project_path` / `project_exists` / `project_basename` / `binary` / `args` / `resume_command`）を返す。agent/Skill が確認→起動の2段階フローを取れるようにするためのもの。`resume_command` は既存の shell-safe 規則のまま eval 可能で、`opencode` / `codex` と shell-safe でない行では `null`（理由は `note` / `error`）になる。既存 `resume` / `search` / `list` の出力は不変
- Codex CLI と OpenCode への導入経路を用意した。Codex は既存の `.claude-plugin/marketplace.json` をそのまま読めるので、`codex plugin marketplace add yoshi47/ai-conversation-search` でプラグインとして入る。OpenCode 向けにはプラグインを用意せず、`skills/index.json`（HTTP カタログ）を追加し、`"skills"` に raw URL を書けば読み込まれるようにした
- バージョンの一致チェック（`scripts/check-versions.sh`）を CI とリリースに追加した。Cargo.toml・plugin.json・marketplace.json・`skills/index.json`・ラッパーの `ACS_WRAPPER_VERSION` のどれかがずれていると CI が落ち、リリースはタグとずれていても止まる

### Changed

- `search` の多語クエリは OR のまま、**全語を含むメッセージを上位に寄せる**ようにした（FTS は単発、Rust 側の順序規則のみ。`--exact`・明示演算子・引用句は不変）。`crit markdown browser` のような探索クエリで部分一致のノイズが上位を埋めにくくなる。全語を含む文書がなくても 0 件にはならない（v0.14.0 の OR 化の動機は維持）。各層内は従来どおり bm25→新着順、`--sort recent` では順序規則は効かない
- タイトルのみ一致（`conversation_summary`）は本文ヒットより下に並べるようにした。本文に同語がないセッションは従来どおり見つかる（recall は不変）が、タイトル行が本文行の上に出て代表を奪うことはなくなる
- `conversation-search` スキルの Level 1 初手を `search "terms" --days 14 --json` から `search "terms" --group-by-session --limit 50 --json`（期間フィルタなし）に変えた。`--days 14` では古いセッションが初手で除外されていた。`--days` は日付が明示されたときのみ付ける（ドキュメントのみ、Rust 無変更）

### Fixed

- OpenCode HTTP カタログ（`skills/index.json`）の `files` を `["conversation-search.md", "REFERENCE.md"]` に変え、命名 Markdown 形式にした。従来の `SKILL.md` だとダウンロード後のソースルート直下が `SKILL.md` になり、V2 ではスキル ID が `conversation-search` ではなくリテラル `SKILL` になっていた。`skills/conversation-search/conversation-search.md`（`SKILL.md` と同内容＋`REFERENCE.md` への誘導付き）を追加し、`SKILL.md` 自体は Claude Code / Codex 用に残した

## [0.17.0] - 2026-09-24

### Changed (breaking)

- **OpenCode の読み取りを v2 のスキーマに置き換えた。v1 の DB は読まない**。v2 では DB（パスは同じ `~/.local/share/opencode/opencode.db`）の `session` / `message` / `part` テーブルが `session_v2` / `session_message` に置き換わった。そのため従来のクエリは失敗し、`Warning: failed to index OpenCode conversations` が出て v2 のセッションが 1 件も入らなかった。v2 に上げると OpenCode 側の DB から v1 のテーブルは消えるので、互換経路は残していない。OpenCode v1 のままだと、インデックス時に同じ警告が出て OpenCode 分がスキップされる（インデックス済みのセッションは残る）

  - 取り込むメッセージは `user` / `assistant` だけ。`system` / `synthetic`（system-reminder）/ `shell` / `compaction` 等は、v1 で user/assistant 以外の role を捨てていたのと同じ扱いにした
  - v2 の `session_v2.time_updated` は、メッセージが追記されても更新されないことがある（手元の DB では大半のセッションで最終メッセージより古かった）。そのため同期カーソルと再インデックスの判定には、セッションとメッセージの `time_updated` の大きいほうを使う

## [0.16.2] - 2026-09-15

セッションのタイトル（会話サマリ）で検索が引けるようになった。あわせて、過去セッションの監査で確定したスキルの誤用フリクションを SKILL.md 側で塞いだ。

### Added

- **タイトル（`conversation_summary`）一致を検索結果に含めるようにした**。タイトルは `conversations` テーブルにあり messages の FTS 索引に入っていないため、本文に同語が無いとタイトルで覚えているセッションが 0 件になっていた。本文 FTS の結果を作ったあと、本文でヒットしていないタイトル一致セッションだけを会話単位のフィルタで引いて合流させる（新テーブルや再インデックスは不要）。ピッカーの live 検索（`search --group-by-session`）経路も同対応で、fzf ヘッダの「titles + content」が実態と一致するようになった

  - 本文と重複するセッションは除外するため、両方に一致する場合は本物の本文行が代表・上位に残る（代表のハイジャックを防ぐ）
  - 日付 / リポジトリ / ソースのフィルタは `conversations` の列（`first_message_at`/`last_message_at` の重なり）で判定するため、代表メッセージの時刻に依存しない
  - 引用句や FTS 演算子クエリ（`foo NOT bar` 等）ではタイトル照合をスキップする。演算子を無視して AND すると `NOT` が反転し除外語をタイトルで拾ってしまうため（本文 FTS 側は従来どおり演算子を尊重する）

  注記: `--group-by-session` の `match_count` は、タイトルのみ一致したセッションを 1 と数える（本文に検索語を含むメッセージがあるわけではない）。統計合計 `total_matched_messages` はこれらを含めない

### Fixed

- **`conversation-search` スキルの SKILL.md で、監査で確定した誤用フリクション5件を塞いだ**（ドキュメントのみ、Rust 無変更）。生 `.jsonl` を `python3`/`json.loads`/`jq` で直接パースする抜け穴とサブエージェント委任時の制約非継承、`--json` の stderr 混入とスキーマ当て推量（`search` と `list` でフィールドが違う）、狭い検索範囲のまま断定する挙動、TodoWrite が使えないコンテキストで MANDATORY 手順が実行不能になる矛盾、`--no-tools` が本文を落とす条件と短縮 ID を `claude --resume` に渡すと失敗する点、をそれぞれ明文化した

## [0.16.1] - 2026-08-20

0.16.0 のリリースノートと `REFERENCE.md` に載せた遡及手順が誤っていたため、その訂正のみ。コードに変更はない。

### Fixed

- **「`index --all --force` で `[Task notification]` を既存インデックスに遡及できる」という記述を訂正した**。実際には遡及しない。`--force` が外すのは `claude_code_sync_state` の mtime によるファイル単位のスキップだけで、その先の `do_index_conversation` には「インデックス済みセッションでは未登録 UUID のメッセージしか INSERT しない」という second-level のスキップがある。本文の導出ロジックを変えても既存行は書き換わらない。正しい遡及手順（SQL の直接適用）を `REFERENCE.md` と 0.16.0 の Migration 節に載せた

  ドキュメントのみの変更だが patch を上げているのは、`REFERENCE.md` がプラグインの同梱物で、`claude plugin update` がバージョン番号でしか更新を判定しないため。番号を上げないと訂正が誰にも届かない

## [0.16.0] - 2026-08-20

セッション UUID を直接渡されたときの摩擦への対応。直前に終わったセッションが引けない点と、`tree` に絞り込みが一切なく利用側が jq を書く羽目になっていた点が主。

### Added

- `tree --role user|assistant`: 片側の発言だけに絞る
- `tree --no-tools`: `[Tool: X]` / `[Tool result]` / 中断ノード、および本文が空になったノードを落とす
- `tree --flat`: 入れ子をやめて平坦な一覧を返す
- `tree --content` / `--content-chars N`: 本文を出す（既定 300 字）。`search` と同じ契約
- `tree` の JSON に `returned_messages` が付いた。`total_messages` は「セッション内の件数」の意味を保つ。絞り込みが 1 件も拾わなかった場合は `.warning` に出る（exit は 0 のまま。フィルタで空になった木と、本当に空の会話は別物）
- **プラグインが Stop フックを同梱するようになった**。従来は `setup-hooks` の手動実行に依存しており、実行していない利用者では自動インデックスがほとんど走っていなかった
- `CONVERSATION_SEARCH_HOOK_TTL`: `hook` サブコマンド専用の TTL（既定 60 秒）。`search`/`tree`/`list` と同じ 300 秒のスタンプを共有していたため、セッション中に一度でも検索していると Stop フックが no-op になっていた。0 にしないのは、Stop がターン毎に発火するため常に stale だと毎ターン全ディレクトリを走査してしまうから

### Changed

- **破壊的変更: `tree --json` が既定で `full_content` を返さなくなった**。`--content` で復帰し、`--content-chars` で長さを制御する。従来は全ノードの本文を無条件に出しており、265 メッセージのセッションで数百 KB がエージェントの文脈に流れ込んでいた。`search` の `--content` オプトインと契約を揃える
- **`tree` が未インデックスのセッションを自動で索引するようになった**。ID が解決できないとき、そのセッションの transcript だけを同期で索引して 1 回引き直す。従来の自動インデックスはデタッチした別プロセスかつ 300 秒デバウンスのため、直前に終了したセッションには構造的に間に合わなかった。Claude Code のセッションのみが対象で、observer セッションは従来どおり除外される
- **サブエージェントの完了通知に `[Task notification] ` の接頭辞が付くようになった**。判定は Claude Code 自身の `origin.kind` による。潰さずタグ付けなのは、本文にエージェントの実際の結果が入っており有用なため。会話サマリの候補からは除外する（先頭 100 字が XML の定型部で、見出しが無意味になるため）
- `tree --flat` が時系列順に並ぶようになった。深さ優先のままだと、ルートが複数あるセッション（resume・sidechain・親が刈られた場合。実インデックスで 5,649 件）で古いメッセージが新しいものの後に来る。末尾 N 件を「直近」として読む使い方が壊れるため
- fzf プレビューが新フラグを使うようになった。従来は同等の処理を jq で手書きしていた
- **`tree` が失敗の原因を区別して伝えるようになった**。従来は「インデックスの破損・ロック」「曖昧なプレフィックス」「observer 等の意図的な除外」「ID の打ち間違い」がすべて `Conversation X not found` の 1 文に潰れており、直せる障害と入力ミスが見分けられなかった

### Added (開発者向け)

- `ACS_BINARY`: ラッパーが解決するバイナリのパスを上書きする。未公開バージョンのビルドに対して `tests/test_pick.sh` を走らせるために必要（従来はそのバージョンのリリースが存在せず、ダウンロードに失敗してテストが丸ごと skip されていた）

### Migration

- **既存インデックスには `[Task notification]` が付かない。再インデックスでも遡及しない**。`--force` が外すのは mtime スキップだけで、既にインデックス済みのセッションでは未登録 UUID のメッセージしか挿入されないため（`src/indexer/claude_code.rs` の `do_index_conversation`）。本文の導出ロジックを変えても既存行は書き換わらない。遡及したい場合は SQL を直接当てる（`messages_au` トリガが FTS を同期するので索引は保たれる）:

  ```sql
  UPDATE messages SET full_content = '[Task notification] ' || full_content
  WHERE message_type = 'user' AND full_content LIKE '<task-notification>%';
  ```
- **0.16.0 より前に `setup-hooks` を実行していてプラグインも導入している場合、`settings.json` 側の `ai-conversation-search hook` を削除してよい**。`setup-hooks` の冪等性チェックは `settings.json` しか見ないためプラグイン側のフックを検出できず、警告も出ないまま Stop が 2 回発火する。WAL なので破損はしないが索引プロセスが二重に走る
- スキルの最低バージョン要件が 0.16.0 に上がった

## [0.15.0] - 2026-08-10

利用中の AI エージェントから届いたフィードバックへの対応。「セッションを俯瞰してから深掘りする」動線が `tree` の不具合で塞がっていた点、検索結果が黙って打ち切られていた点が主。

### Added

- `prune-observer` サブコマンド: 過去にインデックスされた claude-mem observer セッションを削除する。`--dry-run` で件数と対象の一部を確認できる。実行時は確認を求め、stdin が端末でない場合（スクリプト・エージェント経由）は `--yes` がなければ拒否して終了する
- `search --content-chars N`: `--content` で表示する本文の文字数上限（既定 300）。`--content` は `--json` と `--group-by-session` でも効くようになった（JSON では各行に `full_content` と `full_content_truncated` が付く）
- `index --force`: 前回から変更のないファイルも読み直す。`--all` は日付範囲を広げるだけで、処理済みとして記録されたファイルには効かないため

### Changed

- **破壊的変更: `search` / `search --group-by-session` / `list` の `--json` が envelope になった**。従来の裸配列から `{"results": [...], "truncated": bool}` に変わる。打ち切り通知は stderr にしかなく、stdout だけを読む消費側は上限に当たった一覧を「これで全部」と読んでいたため。`.results[]` を読み、`.truncated` を確認すること。`tree` / `context` / `status` は元からオブジェクトで、変更なし。**長時間動いている Claude Code セッションは、旧形式の指示を保持している可能性があるため再起動を推奨**
- **`--json` の `resume_command` がシェルクォートされるようになった**。`cd -- '<path>' && claude --resume <id>` の形になる。空白を含むパスで `cd` が別の場所に落ち、`;` や `$(...)` を含むディレクトリ名なら `eval` 時に任意コマンドが走っていた。パスやセッション ID が安全に表現できない場合（制御文字を含む等）は `null` を返す
- **claude-mem observer セッションをインデックスしなくなった**。observer は一次セッションのツール実行を XML で複製したものと claude-mem が生成した観測ログからなり、どちらも本体は別の場所にある（前者は一次セッション、後者は `~/.claude-mem/claude-mem.db` の `observations` / `session_summaries`、いずれも検索可能）。実 DB では conversations の 78%（21,856/27,964）、messages の 29%（236,341/808,165）を占め、実ヒット 1 件につき複数の重複が付いていた。`CONVERSATION_SEARCH_INDEX_OBSERVER=1` と `--all --force` の併用で従来どおり取り込める
- **`--limit` で結果が打ち切られたとき stderr に通知するようになった**（`-v` の有無によらず）。従来は既定の 20 件で黙って切られており、「ヒットしなかった＝存在しない」と誤読する余地があった。FTS / LIKE フォールバックそれぞれの通常・`--group-by-session` の全 4 経路で検出する
- `search` と `list` の `--limit` に負値を渡すとエラーになる（従来は無制限として扱われていた）。`--group-by-session` 側は以前からエラー
- **`list` も `--limit` の打ち切りを通知するようになった**。従来は `search` にしか通知がなく、上限に当たった一覧が「これで全部」として読まれていた
- **`tree` の解決失敗が exit 1 になった**（破壊的変更）。従来は JSON・human いずれも exit 0 で、human 側はエラーを stdout に出していたため、`$?` を見るスクリプトが「曖昧で選べなかった」を「空の会話」と読んでいた。`.warning` は部分データが返っているので exit 0 のまま
- `CONVERSATION_SEARCH_INDEX_OBSERVER` が `1` 以外の一般的な真偽値（`true` / `yes` / `on` 等）も受理するようになった。認識できない値は stderr に警告する
- 複数行・空白のみの会話サマリが一覧の行レイアウトを壊さなくなった

### Fixed

- **`tree` のノード要約が常に空だった**。`messages.summary` はどのインデクサも書き込まないため、human 出力はアイコンだけの行が並ぶ状態だった。本文の先頭行から生成するようになり、raw トランスクリプト経由の表示と挙動が揃った
- **`tree` が短縮セッション ID を受け付けなかった**。一意な前方一致で解決するようになった。曖昧な場合は候補数を添えてエラーにする（黙って 1 件選ばない）。素の UUID から `oc:` / `codex:` 付きの ID にも解決する
- **FTS5 の DELETE / UPDATE トリガが削除済みメッセージを索引から除去できていなかった**。`message_content_fts` は外部コンテンツ表（`content='messages'`）で、この形では `DELETE FROM message_content_fts WHERE rowid = ?` は削除済みの行を読み直そうとして何も消せない（UPDATE 側は逆に、更新後の値で索引を消すため旧語が検索に残り続ける）。エラーにもならないため孤児エントリが黙って蓄積していた。`messages` の rowid は暗黙かつ再利用されるので、**孤児は最終的に無関係なメッセージを指し、検索がそれをヒットとして返す**。以後は正しい `'delete'` コマンドを使う（マイグレーション 9 で既存 DB のトリガも置き換わる）。既に蓄積した孤児は `prune-observer` の索引再構築で解消する（observer セッションが 0 件でも再構築だけは実行される）
- **`status` の FTS 健全性チェックが上記の孤児を検出できていなかった**。引数なしの `integrity-check` は索引内部の整合しか見ないため、`rank=1` を渡してコンテンツ表との突き合わせまで行うようにした。あわせて、DB を書き込みで開けないだけのケースを「破損」と報告しなくなり、失敗理由と次の一手を stderr に出すようにした
- **`--limit 0` のとき打ち切り通知が出なかった**。結果が空だと通知より先に「No results found」で return していたため、最も誤読しやすいケースで黙っていた
- Codex セッションのタイトルに非 ASCII 文字が含まれ、かつバイト位置 60 が文字の途中に当たると、インデックス実行全体が panic していた

### Note

- 既存 DB の observer 行は自動では削除されない。`prune-observer` を明示的に実行すること。数分かかり、不可逆で、事前のバックアップを推奨する。**ファイルサイズは縮まない**（解放されたページは以後のインデックスで再利用される）
- 破壊的処理をマイグレーションに載せていないのは、マイグレーションが `search` の起動するバックグラウンドインデクサ内で走るため。載せるとアップグレード後の最初の検索で 23 万行の削除が無言で始まり、バックアップを取る間もない

## [0.14.0] - 2026-08-03

### Added

- `search --sort <relevance|recent>`: 並び順の選択。デフォルトは `relevance`（bm25）。`recent` で従来の新着順に戻せる

### Changed

- **検索結果の並び順が bm25 関連度順になった**（従来は新着順）。実 DB（780,740 メッセージ）での計測では、単語 1 つの検索で上位 12 件のうち 10 件を占めていた claude-mem observer の巨大メッセージ（6,783〜51,862 字）が、bm25 の文書長正規化によって上位から消え、12 件すべてが実会話になった
- **多語クエリが AND から OR になった**（FTS 経路のみ）。従来はスペース区切りの語を FTS5 の AND で連結していたため、`パッケージ アップグレード ドキュメント` のような組み合わせは 0 件になりやすかった。OR + bm25 により、より多くの語に一致する文書が上位に来る。`--exact` と明示的な `AND`/`OR`/`NOT` を含むクエリは従来どおり
- `--group-by-session` の代表メッセージが「最新の一致」から「最良スコアの一致」に変更。`--sort=recent` では従来どおり最新（LIKE フォールバック経路では `--sort` によらず従来どおり最新）
- **3 文字未満の語を含むクエリもランキングされるようになった**。従来は短語が 1 つでもあるとクエリ全体が FTS を迂回して全表 LIKE スキャン（AND + 新着順）に落ちていた。現在は 3 文字以上の語を FTS + bm25 で照合し、短語は結果に対する必須の部分一致条件として適用する。実 DB（780,740 メッセージ）での `デプロイ 失敗`（`失敗` が 2 文字）の計測では、上位 6 件が observer transcript（11,444〜91,464 字）6/6 から実会話（99〜1,307 字）6/6 になった。クエリ単体の実行時間は 7.596s → 0.125s（約 60 倍）、CLI 全体では 11.9s → 4.1s（残りは統計収集などの固定コスト）。候補が多く短語がほとんど当たらない最悪ケースでも 2.3s
- **全語が 3 文字未満のとき**（例: `認証 実装`）のみ従来どおり LIKE フォールバック（AND + 新着順）で、`--sort` も効かない。ランキング信号が一切ないため意図的に据え置き

### Fixed

- `OR` 演算子を含むクエリが FTS に届いていなかった。短語判定が語長だけを見ていたため `OR`（2 文字）自体が短語とみなされ、`Docker OR リファクタ` が `%OR%` を含む LIKE-AND として実行されていた（実 DB で本来 7,264 件のところ 136 件）。`AND` / `NOT` は 3 文字のため影響なし

### Note

- 明示的な `AND`/`OR`/`NOT` 演算子は**全オペランドが 3 文字以上のときだけ** FTS にそのまま渡す。3 文字未満のオペランドは FTS でトークン化されず演算子の意味を黙って書き換えてしまうため（`A AND 失敗` が 0 件に、`A NOT 失敗` が何も除外しなくなる）、その場合は演算子を literal として扱う LIKE 経路に回す。短いオペランドを FTS に届けたい場合は引用符で囲む

## [0.13.1] - 2026-07-03

### Added

- UserPromptSubmit hook（`hooks/session-mention-reminder.sh`）: プロンプトに session UUID とセッション系ワードの両方が含まれるとき、`conversation-search` スキル利用のリマインダを additionalContext として注入。description チューニングだけでは確率的だった「UUID 直指定」ケースを決定論的にトリガーする。fail-open 設計（jq 不在・不正 JSON・パターン不一致はすべて silent no-op、ユーザーのプロンプトを絶対にブロックしない）
- `tests/skill-discovery/`: Scenario 6（session UUID 直指定＋結論の検証依頼）を追加。「主タスクがコード検証で UUID が既知だと『検索不要』と合理化されてスキルが選ばれない」再発事故（2026-07-03）を記録

### Fixed

- Manual Install をラッパースクリプト配布に変更し、手動インストールで `pick` / `setup-hooks` が使えなくなる問題を修正

### Changed

- SKILL.md description: 「session UUID がプロンプトにあれば、transcript の場所が自明でも・セッションが別タスク（結論検証・続き作業）の材料でも必ずこのスキルを使う。`~/.claude/projects` を find/grep しない」という境界を追記。decision table にも該当行を追加
- SKILL.md: `context` コマンドの引数表記を `<MESSAGE_UUID>` に明確化（session UUID を渡す誤誘導を防止）
- CI: clippy + rustfmt lint、CI workflow、lefthook hooks を追加し、rustfmt を全体適用

## [0.13.0] - 2026-06-17

### Added

- `hook` subcommand: lightweight trigger for background indexing, designed for use as a Claude Code Stop hook (exits in <50ms when index is fresh)
- `setup-hooks` subcommand: idempotently adds a Stop hook to `~/.claude/settings.json` so the search index updates automatically after every conversation turn
- Fast path in wrapper script: `hook` subcommand skips binary download and DB init checks

## [0.12.4] - 2026-06-11

### Fixed

- 日本語など multibyte コンテンツの検索スニペット抽出で char boundary panic が発生する問題を修正（`extract_snippet`/`find_term` を Unicode case-insensitive かつ char-boundary 安全な実装に書き直し）
- `tree <session-id>` が孤児 conversation 行（v0.12.1 以前のバグ等で conversations 行はあるが messages が未登録）に対して空のツリーを返していた問題: raw JSONL トランスクリプトからツリーを構築するフォールバックを追加。malformed 行のスキップ数や記録メッセージ数との差分も warning で明示し、ファイル破損とセッション不一致を区別したエラーを返す
- raw フォールバックと `repair_orphan_conversations` を claude_code source に限定（Codex/OpenCode の rollout ファイルを Claude Code スキーマで誤パースしたり、修復不能な行を削除したりしない）

### Added

- `status` に orphan conversation rows のカウントを追加（1件以上なら `index --all` での修復を stderr で案内）
- `tree` の出力（JSON 含む）に `warning` フィールドを追加（raw フォールバック発動時の通知用）

### Changed

- README / SKILL.md: 手動インストールしたバイナリ（`~/.local/bin` / `~/.cargo/bin`）がプラグインラッパーを shadow して stale になる version drift の注意書きを追加
- CI: release workflow の actions を Node 24 メジャー（checkout@v6, upload-artifact@v7, download-artifact@v8）へ bump

## [0.12.3] - 2026-06-01

### Changed

- `conversation-search` スキルの frontmatter description を、スキル自身が何をするかだけで語る自己記述に書き直し（「過去のセッションを確認/把握して」「どんな内容/話だった(っけ)」「中身を把握」など内容把握目的の日本語トリガーを追記）。「セッション」という語が明示されたら resume 目的でなくてもこのスキルを使う、という判断基準を明確化
- SKILL.md 本文の "When to Use" セクションを、生トランスクリプトを読むことの価値を中心とした記述に整理（判断テーブルを ✅ のみに簡素化）
- `.claude-plugin/plugin.json` / `.claude-plugin/marketplace.json` の description を同方針で更新
- `tests/skill-discovery/` のシナリオを、`conversation-search` が選択されるか・実トランスクリプトを読むかという観点に整理し、Scenario 5（内容把握目的で「過去のセッションを確認」）を追加

## [0.12.2] - 2026-05-28

### Changed

- `conversation-search` スキルの frontmatter description を強化（「どのセッション」「セッションID」「どこで話した/やった/確認した」「続きやりたい」など実発話パターンの日本語トリガーと GitHub PR/issue URL トリガーを追記。1024 chars 上限内に収まるよう調整）
- SKILL.md 本文に "When to Use This vs Memory/Observation Tools" セクションを追加し、resumable session ID が必要なケースと要約で十分なケースの使い分けを明示
- SKILL.md の Examples に "Example 5: GitHub PR/Issue URL" を追加（PR/Issue 番号を `.jsonl` FTS に直接ぶつけるパターン）
- `.claude-plugin/plugin.json` / `.claude-plugin/marketplace.json` の description を OpenCode/Codex 対応の文言に統一

### Added

- `tests/skill-discovery/` を新設し、skill discoverability を subagent ベースで検証する手動テストハーネスを整備（4 シナリオ + RED-GREEN-REFACTOR 手順）
- `CLAUDE.md` の Release セクションにリリース前 skill discoverability 手動チェック項目を追加

## [0.12.1] - 2026-05-25

### Fixed

- 会話インデックスのアトミック性を修正: 単一トランザクション化により `conversations.message_count > 0` なのに `messages` テーブルにレコードがない孤立行が発生するバグを解消
- Claude Code の resume セッションが同一 `message_uuid` を再エミットした際の PRIMARY KEY 衝突を `INSERT OR IGNORE` で安全に処理（衝突によりトランザクション全体がロールバックする問題を回避）
- `index` 実行時に既存 DB の孤立 conversation 行を自動修復（`repair_orphan_conversations`）。次回 index で JSONL から再構築される
- ファイル mtime 取得失敗時に永久スキップせず次回再試行するよう変更（理由をログ出力）
- `message_count` をパース時の JSONL 行数ではなく実 INSERT 後の `COUNT(*)` から再計算

## [0.12.0] - 2026-04-23

### Added

- `pick` コマンドをライブ全文検索対応に刷新（検索しながら結果を絞り込んでセッション選択）
- セッション単位でのグループ化検索機能を実装

## [0.11.0] - 2026-04-11

### Added

- `--here` オプションを追加して現在のディレクトリでの会話検索をサポート
- 対話型セッションピッカー機能を追加（検索結果からセッションを選択して再開）
- 会話検索スキルの使用ケースを拡張

## [0.10.0] - 2026-04-08

### Added

- 複数の Claude プロファイルディレクトリを自動検出してスキャン（`~/.claude`, `~/.claude-personal` 等）
- `CONVERSATION_SEARCH_EXTRA_DIRS` 環境変数で追加スキャンディレクトリを指定可能（コロン区切り、`~` 展開対応）
- ディレクトリ検出・読み取り失敗時の警告ログ出力

### Fixed

- summarizer プロジェクトハッシュのキャッシュが複数ディレクトリ間で誤って共有されるバグを修正

## [0.9.0] - 2026-03-30

### Added

- `status` コマンドを追加（索引の健全性・カバレッジ表示）
- 検索結果をセッション単位でグループ化する `--group-by-session` オプション
- 完全一致検索用の `--exact` フラグ（FTS5 演算子インジェクション対策含む）
- 検索統計（スキャン対象セッション数、マッチ数など）の追跡・表示
- インデックスされていないファイルの警告を検索結果に表示
- JSON 出力に `resume_command` フィールドを自動注入

### Fixed

- FTS integrity-check が read-only 接続で常に失敗するバグを修正

## [0.8.0] - 2026-03-28

### Changed

- 自動インデックスを背景プロセスに移行（TTLベースのクールダウン付き、CLIをブロックしない設計に）
- スキルのインストール処理を関数化し、バージョン指定・自動アップグレードに対応

### Removed

- `--no-index` / `--force-index` オプションを `search`, `list`, `context` コマンドから削除（バックグラウンドインデックスに置き換え）

## [0.7.2] and earlier

See [git log](https://github.com/yoshi47/ai-conversation-search/commits/main) for previous changes.
