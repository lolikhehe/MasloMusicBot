//! Japanese translations. Keys are the English source strings from `i18n.rs`.
pub fn lookup(english: &str) -> Option<&'static str> {
    match english {
        "English" => Some("英語"),
        "⚖️ <b>Use responsibly.</b> Download only music you own, that is licensed under a free licence, or that you are otherwise allowed to copy. You are responsible for how you use this bot. The bot does not bypass DRM or paid access, and it stores only metadata plus Telegram file identifiers." => {
            Some(
                "⚖️ <b>責任ある利用をお願いします。</b> 自分が所有している音源、自由ライセンスのもの、またはコピーが許可されている音源のみをダウンロードしてください。このボットの利用方法についての責任は利用者にあります。ボットはDRMや有料アクセスを回避せず、保存するのはメタデータとTelegramのファイル識別子のみです。",
            )
        }
        "🎵 <b>Music Bot</b>\n\nSend a track link, an album link, or just <code>Artist — Title</code>. I will find the track and send it as audio with tags and cover.\n\nYou can also use me inline: type <code>@this_bot song</code> in any chat." => {
            Some(
                "🎵 <b>Music Bot</b>\n\n曲のリンク、アルバムのリンク、あるいは <code>アーティスト — タイトル</code> だけでも送信してください。曲を見つけて、タグとジャケット付きの音声として送ります。\n\nインラインでも使えます。任意のチャットで <code>@this_bot song</code> と入力してください。",
            )
        }
        "<b>How to use</b>\n\n• Private chat: send a link or <code>Artist — Title</code>.\n• Inline: <code>@this_bot query</code> in any chat. Empty query with ListenBrainz connected proposes what you're playing now.\n• Albums and playlists are downloaded one track at a time with a progress message. Use <code>/alb &lt;name&gt;</code> to find an album by title.\n• Repeat requests are served from cache.\n\n<b>Commands</b>\n/start — about the bot\n/help — this help\n/settings — language, quality (kbps or FLAC lossless), source, tags, stats and auto-delete\n/alb &lt;name&gt; — find an album, view band/album info and download it\n/lb [nick|off] — connect ListenBrainz (empty inline query suggests what you're playing)\n/import [list] — import a playlist; with no argument the next message (file or Artist – Title lines) is used\n/profile [period] — listening stats and top tracks (ListenBrainz or local history; enable in /settings)\n/collage &lt;tracks|albums|artists&gt; [3x3..10x10] [period] — PNG chart of top items (ListenBrainz or local history)\n/genres [5..20] [period] — genre chart from your downloads (enable the analyzer in /settings)\n/lyrics [Artist — Title] — song lyrics from public sources (no argument: last track; or reply to an audio)\n/changelog — show the release notes\n/me — your own counters and favourite genres\n/queue — recent download jobs\n/cancel &lt;id&gt; — cancel an active download\n/stop — cancel all your active actions at once\n/convert auto|m4a|mp3|flac|opus — output format; reply to a track to convert that one\n/normalize on|off — ffmpeg loudnorm pass\n/playlist &lt;name&gt; — search public playlists\n/fav — your saved ⭐ tracks (tap ☆ under a track to save it)\n/similar — reply to one of my tracks: up to 10 similar tracks\n/artist &lt;name&gt; — top tracks of an artist\n/cover — reply to one of my tracks: full-size album cover\n/albums — your saved albums\n/recognize — reply to an audio file: identify it by sound\n/groupmode on|off — admin: allow the bot in this group\n/history [period] — your recent listening history\n/dynamics [period] — genre dynamics over time chart\n/digest daily|weekly|off — personal digest to your private chat\n/digest quiet HH-HH|off — quiet hours in UTC\n/digest status — current digest schedule" => {
            Some(
                "<b>使い方</b>\n\n• プライベートチャット: リンクまたは <code>アーティスト — タイトル</code> を送信してください。\n• インライン: 任意のチャットで <code>@this_bot query</code>。ListenBrainz を接続済みで検索語を空にすると、再生中の曲を提案します。\n• アルバムやプレイリストは進捗表示付きで1曲ずつダウンロードします。<code>/alb &lt;name&gt;</code> でタイトルからアルバムを探せます。\n• 同じリクエストはキャッシュから返されます。\n\n<b>コマンド</b>\n/start — ボットについて\n/help — このヘルプ\n/settings — 言語、音質（kbps または FLAC ロスレス）、検索元、タグ、統計、自動削除\n/alb &lt;name&gt; — アルバムを検索し、バンド/アルバム情報を表示してダウンロード\n/lb [nick|off] — ListenBrainz を接続（空のインライン検索で再生中の曲を提案）\n/import [list] — プレイリストをインポート。引数なしの場合、次のメッセージ（ファイルまたは「アーティスト – タイトル」形式の行）を使用します\n/profile [period] — 再生統計とトップ曲（ListenBrainz またはローカル履歴；/settings で有効化）\n/collage &lt;tracks|albums|artists&gt; [3x3..10x10] [period] — トップ項目のPNGコラージュ（ListenBrainz またはローカル履歴）\n/genres [5..20] [period] — ダウンロード履歴からジャンルチャート（/settings でアナライザーを有効にしてください）\n/lyrics [アーティスト — タイトル] — 公開ソースから歌詞を取得（引数なし: 最後の曲、または音声に返信）\n/changelog — リリースノートを表示\n/me — 自分のカウンターとお気に入りジャンル\n/queue — 最近のダウンロード状況\n/cancel &lt;id&gt; — 進行中のダウンロードをキャンセル\n/stop — 自分の進行中の操作をすべてキャンセル\n/convert auto|m4a|mp3|flac|opus — 出力形式。曲に返信するとその曲だけを変換\n/normalize on|off — ffmpeg loudnorm による音量正規化\n/playlist &lt;name&gt; — 公開プレイリストを検索\n/fav — 保存済みの⭐曲（曲の下の☆をタップして保存）\n/similar — 私の曲に返信：似た曲を最大10件\n/artist &lt;名前&gt; — アーティストの人気曲\n/cover — 私の曲に返信：フルサイズのアルバムジャケット\n/albums — 保存したアルバム\n/recognize — 音声ファイルに返信：音で特定する\n/groupmode on|off — 管理者: このグループでのボット利用を許可\n/history [period] — 最近の再生履歴\n/dynamics [period] — ジャンルの経年変化チャート\n/digest daily|weekly|off — プライベートチャットへの個人ダイジェスト\n/digest quiet HH-HH|off — UTC の静寂時間\n/digest status — 現在の設定",
            )
        }
        "{base}\n\n<b>Admin</b>\n/stats — counters\n/ban &lt;id&gt;\n/unban &lt;id&gt;\n/purge &lt;key or url&gt;\n/broadcast &lt;text&gt; — one-off notice to all known users" => {
            Some(
                "{base}\n\n<b>管理者</b>\n/stats — カウンター\n/ban &lt;id&gt;\n/unban &lt;id&gt;\n/purge &lt;キーまたは URL&gt;\n/broadcast &lt;text&gt; — 既知の全ユーザーへの一度限りの通知",
            )
        }
        "📝 Usage: <code>/lyrics Artist — Title</code>\nOr send <code>/lyrics</code> after a track, or reply to an audio message with <code>/lyrics</code>." => {
            Some(
                "📝 使い方: <code>/lyrics Artist — Title</code>\nまたは曲の送信後に <code>/lyrics</code> を送るか、音声メッセージに <code>/lyrics</code> と返信してください。",
            )
        }
        "🔎 Looking up lyrics…" => Some("🔎 歌詞を検索中…"),
        "<b>Lyrics</b>" => Some("<b>歌詞</b>"),
        "timestamped" => Some("タイムスタンプ付き"),
        "plain text" => Some("プレーンテキスト"),
        "😕 Lyrics not found in the public sources (LRCLIB, lyrics.ovh)." => {
            Some("😕 公開ソース（LRCLIB、lyrics.ovh）で歌詞が見つかりませんでした。")
        }
        "Send a track first, reply to an audio message, or pass a query: <code>/lyrics Artist — Title</code>." => {
            Some(
                "まず曲を送信するか、音声メッセージに返信するか、検索語を指定してください: <code>/lyrics Artist — Title</code>。",
            )
        }
        "📄 Download .lrc" => Some("📄 .lrc をダウンロード"),
        "🔄 Other source" => Some("🔄 別のソース"),
        "📄 LRC file saved. Drop it next to the audio in your player." => Some(
            "📄 LRCファイルを保存しました。プレイヤーの音声ファイルと同じ場所に置いてください。",
        ),
        "😕 The other public source has no lyrics for this track." => {
            Some("😕 別の公開ソースにもこの曲の歌詞はありません。")
        }
        "<b>What's new</b>\n\n" => Some("<b>新機能</b>\n\n"),
        "<b>Your stats</b>" => Some("<b>あなたの統計</b>"),
        "Tracks counted" => Some("集計された曲数"),
        "Listens" => Some("再生回数"),
        "Genres" => Some("ジャンル数"),
        "Audio time" => Some("音声の再生時間"),
        "top: /genres" => Some("トップ: /genres"),
        "⏳ This download is already being processed by another instance." => {
            Some("⏳ このダウンロードは別のインスタンスですでに処理中です。")
        }
        "🛑 Download cancelled." => Some("🛑 ダウンロードをキャンセルしました。"),
        "<b>Recent downloads</b>\n\n" => Some("<b>最近のダウンロード</b>\n\n"),
        "No downloads yet." => Some("まだダウンロードはありません。"),
        " · 🛑 cancelling" => Some(" · 🛑 キャンセル中"),
        "Usage: <code>/cancel &lt;job id from /queue&gt;</code>" => {
            Some("使い方: <code>/cancel &lt;/queue のジョブID&gt;</code>")
        }
        "🛑 Cancellation requested." => Some("🛑 キャンセルを要求しました。"),
        "No active job with that id." => Some("そのIDの進行中のジョブはありません。"),
        "Usage: <code>/convert auto|m4a|mp3|flac|opus</code> — applies to your next downloads. Reply to a track with <code>/convert &lt;format&gt;</code> to convert that track." => {
            Some(
                "使い方: <code>/convert auto|m4a|mp3|flac|opus</code> — 次のダウンロードから適用されます。曲に <code>/convert &lt;形式&gt;</code> と返信するとその曲を変換します。",
            )
        }
        "This message is not a downloaded track I can convert." => {
            Some("このメッセージは変換できるダウンロード済みの曲ではありません。")
        }
        "Converted to" => Some("変換先"),
        "Conversion failed" => Some("変換に失敗しました"),
        "Stopped: {jobs} download(s), {prompts} pending action(s)." => {
            Some("停止しました: ダウンロード {jobs} 件、保留中の操作 {prompts} 件。")
        }
        "Output format" => Some("出力形式"),
        "ℹ️ Album & artist info" => Some("ℹ️ アルバムとアーティストの情報"),
        "⭐ Added to favorites." => Some("⭐ お気に入りに追加しました。"),
        "Removed from favorites." => Some("お気に入りから削除しました。"),
        "⭐ Your favorites" => Some("⭐ お気に入り"),
        "Nothing saved yet — tap ☆ under any track." => {
            Some("まだ何もありません — 曲の下の ☆ をタップ。")
        }
        "Reply to one of my tracks with /similar." => {
            Some("私の曲に /similar で返信してください。")
        }
        "No similar tracks found." => Some("似た曲は見つかりませんでした。"),
        "🎧 Similar to «{track}»" => Some("🎧 «{track}» に似た曲"),
        "Usage: /artist &lt;name&gt;" => Some("使い方: /artist &lt;名前&gt;"),
        "Artist not found in the catalog." => Some("カタログにアーティストが見つかりません。"),
        "🎤 Top tracks of {name}" => Some("🎤 {name} の人気曲"),
        "Reply to one of my tracks with /cover." => Some("私の曲に /cover で返信してください。"),
        "This track has no cover." => Some("この曲にはカバーがありません。"),
        "⚙ Advanced" => Some("⚙ 詳細設定"),
        "<b>Advanced settings</b>" => Some("<b>詳細設定</b>"),
        "on" => Some("オン"),
        "off" => Some("オフ"),
        "Usage: <code>/normalize on|off</code> (ffmpeg loudnorm, opt-in)." => {
            Some("使い方: <code>/normalize on|off</code> (ffmpeg loudnorm、任意設定)。")
        }
        "Admin only. Usage: <code>/groupmode on|off</code>" => {
            Some("管理者のみ。使い方: <code>/groupmode on|off</code>")
        }
        "✅ Group mode enabled." => Some("✅ グループモードを有効にしました。"),
        "🛑 Group mode disabled." => Some("🛑 グループモードを無効にしました。"),
        "🔎 Searching public playlists…" => Some("🔎 公開プレイリストを検索中…"),
        "Playlists" => Some("プレイリスト"),
        "😕 No public playlists found." => Some("😕 公開プレイリストが見つかりませんでした。"),
        "Usage: <code>/playlist &lt;name&gt;</code> — search public playlists (Deezer). Apple Music links already work as album URLs." => {
            Some(
                "使い方: <code>/playlist &lt;name&gt;</code> — 公開プレイリストを検索します (Deezer)。Apple Music のリンクはアルバムURLとしてそのまま使えます。",
            )
        }
        "Usage: <code>/broadcast &lt;text&gt;</code>" => {
            Some("使い方: <code>/broadcast &lt;text&gt;</code>")
        }
        "Broadcast complete" => Some("配信完了"),
        "Usage: <code>/genres [5..20] [week|month|3m|6m|year|all]</code>" => {
            Some("使い方: <code>/genres [5..20] [week|month|3m|6m|year|all]</code>")
        }
        "<b>Settings</b>" => Some("<b>設定</b>"),
        "Quality" => Some("音質"),
        "Language" => Some("言語"),
        "Search source (inline)" => Some("検索元 (インライン)"),
        "Tags (album + genres)" => Some("タグ (アルバム + ジャンル)"),
        "ListenBrainz" => Some("ListenBrainz"),
        "not connected (setup: /lb)" => Some("未接続 (設定: /lb)"),
        "HQ cover (1000px)" => Some("HQジャケット (1000px)"),
        "Stats + collages" => Some("統計 + コラージュ"),
        "Genre analyzer" => Some("ジャンルアナライザー"),
        "🏷 Tags: album + genre" => Some("🏷 タグ: アルバム + ジャンル"),
        "🎛 Genre analyzer" => Some("🎛 ジャンルアナライザー"),
        "📊 Genre chart" => Some("📊 ジャンルチャート"),
        "🎛 Enable the genre analyzer in /settings first." => {
            Some("🎛 まず /settings でジャンルアナライザーを有効にしてください。")
        }
        "No genre data yet — download a few tracks with the analyzer enabled." => Some(
            "ジャンルデータがまだありません — アナライザーを有効にして数曲ダウンロードしてください。",
        ),
        "Could not build the genre chart." => Some("ジャンルチャートを作成できませんでした。"),
        "Your genres" => Some("あなたのジャンル"),
        "{listens} listens · {genres} genres" => Some("{listens} 回再生 · {genres} ジャンル"),
        "Usage: /genres [5..20] — number of bars." => {
            Some("使い方: /genres [5..20] — 棒グラフの本数。")
        }
        "📊 Stats + collages" => Some("📊 統計 + コラージュ"),
        "🎵 ListenBrainz is temporarily unavailable." => {
            Some("🎵 ListenBrainz は現在一時的に利用できません。")
        }
        "🎵 ListenBrainz connected as <b>{nick}</b>. In inline mode with an empty query the bot will now suggest what you're playing.\nDisconnect: /lb off" => {
            Some(
                "🎵 <b>{nick}</b> として ListenBrainz に接続しました。これでインラインモードで検索語を空にすると再生中の曲を提案します。\n切断: /lb off",
            )
        }
        "🎵 ListenBrainz: not connected.\nConnect: /lb &lt;your nickname&gt; — inline empty query will suggest what's playing now." => {
            Some(
                "🎵 ListenBrainz: 未接続です。\n接続: /lb &lt;ニックネーム&gt; — 空のインライン検索で再生中の曲を提案します。",
            )
        }
        "🔌 ListenBrainz disconnected." => Some("🔌 ListenBrainz を切断しました。"),
        "⚠️ ListenBrainz says there is no such user. Check the nickname spelling at listenbrainz.org." => {
            Some(
                "⚠️ ListenBrainz にそのユーザーは存在しません。listenbrainz.org でニックネームの綴りを確認してください。",
            )
        }
        "✅ Connected as <b>{nick}</b>, but no recent listens yet. Make sure your player submits to listenbrainz.org." => {
            Some(
                "✅ <b>{nick}</b> として接続しましたが、最近の再生履歴がまだありません。プレイヤーが listenbrainz.org に送信していることを確認してください。",
            )
        }
        "✅ Connected as <b>{nick}</b>. Now playing: <b>{track}</b>. In inline mode, an empty query will propose it." => {
            Some(
                "✅ <b>{nick}</b> として接続しました。再生中: <b>{track}</b>。インラインモードで検索語を空にするとこの曲を提案します。",
            )
        }
        "⚠️ Invalid ListenBrainz username (1–64 latin letters, digits, _, - or .)." => {
            Some("⚠️ ListenBrainz のユーザー名が無効です (1–64文字の英字、数字、_、- または .)。")
        }
        "▶ Now playing: {track}" => Some("▶ 再生中: {track}"),
        "FLAC (lossless)" => Some("FLAC (ロスレス)"),
        "🖼 HQ cover (1000px)" => Some("🖼 HQジャケット (1000px)"),
        "⚠️ Your chosen search source is blocked by the server config — the bot falls back to YouTube. Ask the operator to enable it (SEARCH_PROVIDERS)." => {
            Some(
                "⚠️ 選択した検索元はサーバー設定でブロックされているため、ボットは YouTube にフォールバックします。管理者に有効化を依頼してください (SEARCH_PROVIDERS)。",
            )
        }
        "✅ Settings saved." => Some("✅ 設定を保存しました。"),
        "🇬🇧 English" => Some("🇬🇧 英語"),
        "🌐 Language" => Some("🌐 言語"),
        "<b>Language</b>\nPick the interface language:" => {
            Some("<b>言語</b>\nインターフェースの言語を選択してください:")
        }
        "« Back" => Some("« 戻る"),
        "◀ Back" => Some("◀ 戻る"),
        "⬇️ Downloading… this usually takes a few seconds." => {
            Some("⬇️ ダウンロード中… 通常は数秒かかります。")
        }
        "🔎 Searching…" => Some("🔎 検索中…"),
        "Nothing found. Try a different spelling or paste a direct link." => {
            Some("何も見つかりませんでした。綴りを変えるか、直接リンクを貼り付けてください。")
        }
        "🚫 You are not allowed to use this bot." => {
            Some("🚫 このボットを使用する権限がありません。")
        }
        "⛔ Admins only." => Some("⛔ 管理者のみです。"),
        "⏳ Too many requests. Limit: {per_minute} per minute." => {
            Some("⏳ リクエストが多すぎます。上限: 1分あたり {per_minute} 件。")
        }
        "ℹ️ Bot is disabled in this group. An admin can enable it with /groupmode on, or message me in a private chat." => {
            Some(
                "ℹ️ このグループではボットが無効になっています。管理者が /groupmode on で有効にするか、プライベートチャットで話しかけてください。",
            )
        }
        "🔒 This track is private or requires signing in, so I cannot download it." => {
            Some("🔒 この曲は非公開かログインが必要なため、ダウンロードできません。")
        }
        "🌍 This track is region locked and is not available from the bot's location." => {
            Some("🌍 この曲は地域制限があり、ボットの所在地からは利用できません。")
        }
        "⏱ The track is too long. Maximum duration is {} minutes." => {
            Some("⏱ 曲が長すぎます。最大時間は {} 分です。")
        }
        "📦 The file is too large. Maximum size is {} MB." => {
            Some("📦 ファイルが大きすぎます。最大サイズは {} MB です。")
        }
        "🔍 I could not find that track on the available sources." => {
            Some("🔍 利用可能なソースでその曲が見つかりませんでした。")
        }
        "🤷 This link is not supported, or it needs a paid/DRM-protected source. Try a direct track link or search by name." => {
            Some(
                "🤷 このリンクは対応していないか、有料・DRM保護されたソースが必要です。曲の直接リンクか名前検索をお試しください。",
            )
        }
        "🚫 {} is disabled on this bot." => Some("🚫 {} はこのボットでは無効です。"),
        "📡 The source is temporarily unavailable. Please try again in a moment." => {
            Some("📡 ソースが一時的に利用できません。少し待ってからもう一度お試しください。")
        }
        "🎧 I downloaded the track but could not prepare the audio file." => {
            Some("🎧 曲をダウンロードしましたが、音声ファイルを準備できませんでした。")
        }
        "⚠️ Something went wrong while preparing the track. Please try again." => {
            Some("⚠️ 曲の準備中に問題が発生しました。もう一度お試しください。")
        }
        "💿 <b>{title}</b>\n{count} track(s). Download the whole collection?" => {
            Some("💿 <b>{title}</b>\n{count}曲あります。アルバム全体をダウンロードしますか？")
        }
        "⬇ Download all" => Some("⬇ すべてダウンロード"),
        "Cancel" => Some("キャンセル"),
        "Cancelled." => Some("キャンセルしました。"),
        "💿 Loading the album…" => Some("💿 アルバムを読み込み中…"),
        "💿 <b>{title}</b>\n{count} track(s) queued." => {
            Some("💿 <b>{title}</b>\n{count}曲をキューに追加しました。")
        }
        "💿 {current}/{total} — {title}" => Some("💿 {current}/{total} — {title}"),
        "✅ Album finished: {ok} sent, {failed} failed." => {
            Some("✅ アルバム完了: {ok}件送信、{failed}件失敗。")
        }
        "This album or playlist has no downloadable tracks." => {
            Some("このアルバムまたはプレイリストにはダウンロードできる曲がありません。")
        }
        " and {extra} more" => Some(" と 他{extra}件"),
        "⚠ Failed: {list}{more}.\nSend /alb again — the finished tracks will come from cache instantly." => {
            Some(
                "⚠ 失敗: {list}{more}.\n/alb を再実行してください — 成功した曲はキャッシュから即座に送られます。",
            )
        }
        "Usage: /alb &lt;album name&gt;\nExample: /alb Master of Puppets" => {
            Some("使い方: /alb &lt;アルバム名&gt;\n例: /alb Master of Puppets")
        }
        "🔎 Searching albums…" => Some("🔎 アルバムを検索中…"),
        "<b>Albums for</b> «{query}»\nPick one:" => {
            Some("<b>検索結果:</b> «{query}»\n1つ選んでください:")
        }
        "No albums found. Try a different artist or album title." => Some(
            "アルバムが見つかりませんでした。アーティスト名やアルバム名を変えてお試しください。",
        ),
        " · {count} tracks" => Some(" · {count}曲"),
        "<b>Stats</b>\nCached tracks: <b>{}</b>\nKnown users: <b>{}</b>\nSuccessful sends: <b>{}</b>\nUptime: <b>{uptime}</b>" => {
            Some(
                "<b>統計</b>\nキャッシュ済み曲数: <b>{}</b>\n既知ユーザー数: <b>{}</b>\n送信成功数: <b>{}</b>\n稼働時間: <b>{uptime}</b>",
            )
        }
        "🆕 <b>Bot update</b>\n\n{notes}\n\n💬 Developer channel: @maslougazIA" => {
            Some("🆕 <b>ボットの更新</b>\n\n{notes}\n\n💬 開発者チャンネル: @maslougazIA")
        }
        "🗑 Purged <code>{key}</code> from cache." => {
            Some("🗑 キャッシュから <code>{key}</code> を削除しました。")
        }
        "That key is not in the cache." => Some("そのキーはキャッシュにありません。"),
        "🚫 User {user_id} banned." => Some("🚫 ユーザー {user_id} をBANしました。"),
        "✅ User {user_id} unbanned." => Some("✅ ユーザー {user_id} のBANを解除しました。"),
        "Usage: /purge &lt;cache key or track URL&gt;" => {
            Some("使い方: /purge &lt;キャッシュキーまたは曲のURL&gt;")
        }
        "⌛ This result has expired. Please search again." => {
            Some("⌛ この検索結果は期限切れです。もう一度検索してください。")
        }
        "✅ Sent: {title}" => Some("✅ 送信しました: {title}"),
        "🔎 Results for “{query}” ({count}):" => Some("🔎 “{query}” の検索結果 ({count}件):"),
        "Usage: /ban &lt;numeric user id&gt;" => Some("使い方: /ban &lt;数値のユーザーID&gt;"),
        "Open bot" => Some("ボットを開く"),
        "📩 Sent to your private messages with the bot." => {
            Some("📩 ボットとのプライベートメッセージに送信しました。")
        }
        "⏳ Preparing the track…" => Some("⏳ 曲を準備中…"),
        "Send /import followed by a playlist (Artist – Title lines), or just /import and then send the file or the list in the next message." => {
            Some(
                "/import の後にプレイリスト（「アーティスト – タイトル」形式の行）を送るか、/import だけを送って次のメッセージでファイルまたはリストを送信してください。",
            )
        }
        "📥 Waiting for the playlist. Send a CSV/TXT/JSON file (Spotify, TuneMyMusic, Soundiiz export) or paste lines like <code>Artist – Title</code>. Send <code>cancel</code> to abort." => {
            Some(
                "📥 プレイリストを待っています。CSV/TXT/JSON ファイル（Spotify、TuneMyMusic、Soundiiz のエクスポート）を送るか、<code>Artist – Title</code> 形式の行を貼り付けてください。中止するには <code>cancel</code> を送ってください。",
            )
        }
        "🛑 Playlist import cancelled." => {
            Some("🛑 プレイリストのインポートをキャンセルしました。")
        }
        "🔎 Matching {count} imported tracks…" => {
            Some("🔎 {count}曲のインポート済み曲を照合中…")
        }
        "No tracks found in that playlist." => {
            Some("そのプレイリストには曲が見つかりませんでした。")
        }
        "Too many tracks; import at most {max} at a time." => {
            Some("曲数が多すぎます。一度にインポートできるのは最大 {max} 曲です。")
        }
        "Could not read that playlist file." => {
            Some("そのプレイリストファイルを読み込めませんでした。")
        }
        "📊 Enable stats + collages in /settings first." => {
            Some("📊 まず /settings で統計 + コラージュを有効にしてください。")
        }
        "No listening data yet. Play tracks here or connect ListenBrainz via /lb <nick>." => Some(
            "再生データがまだありません。ここで曲を再生するか /lb <nick> で ListenBrainz を接続してください。",
        ),
        "Usage: /profile [7d|1m|3m|6m|1y|all]" => Some("使い方: /profile [7d|1m|3m|6m|1y|all]"),
        "Usage: /collage <tracks|albums|artists> [3x3..10x10] [7d|1m|3m|6m|1y|all]" => {
            Some("使い方: /collage <tracks|albums|artists> [3x3..10x10] [7d|1m|3m|6m|1y|all]")
        }
        "📊 <b>{name}</b>\nListens (all time): <b>{playcount}</b>\nLibrary (all time): {tracks} tracks · {albums} albums · {artists} artists" => {
            Some(
                "📊 <b>{name}</b>\n再生数 (全期間): <b>{playcount}</b>\nライブラリ (全期間): {tracks}曲 · {albums}アルバム · {artists}アーティスト",
            )
        }
        "\nCountry: {country}" => Some("\n国: {country}"),
        "\n\n<b>Top tracks ({period}):</b>" => Some("\n\n<b>トップ曲 ({period}):</b>"),
        "🎨 Generating collage…" => Some("🎨 コラージュを生成中…"),
        "Could not build the collage (no listening data found for this period)." => {
            Some("コラージュを作成できませんでした (この期間の再生データが見つかりません)。")
        }
        "⏳ Downloading: {track}" => Some("⏳ ダウンロード中: {track}"),
        "<b>Listening history</b> · {period}\n\n" => Some("<b>再生履歴</b> · {period}\n\n"),
        "Nothing in this period yet — send a track first." => {
            Some("この期間のデータはまだありません — まず曲を送信してください。")
        }
        "\n… and {hidden} earlier\n" => Some("\n… 他に{hidden}件\n"),
        "Usage: <code>/history [7d|1m|3m|6m|1y|all]</code>" => {
            Some("使い方: <code>/history [7d|1m|3m|6m|1y|all]</code>")
        }
        "Genre dynamics" => Some("ジャンルの推移"),
        "{cells} genre-points · {buckets} buckets · {period}" => {
            Some("{cells}ジャンルポイント · {buckets}区間 · {period}")
        }
        "No timed genre data yet. Enable the analyzer in /settings and download a few tracks." => {
            Some(
                "時刻付きのジャンルデータがまだありません。/settings でアナライザーを有効にして数曲ダウンロードしてください。",
            )
        }
        "Could not build the dynamics chart." => Some("推移チャートを作成できませんでした。"),
        "Usage: <code>/dynamics [7d|1m|3m|6m|1y|all]</code>" => {
            Some("使い方: <code>/dynamics [7d|1m|3m|6m|1y|all]</code>")
        }
        "Usage:\n<code>/digest daily|weekly</code> — enable (default 09:00 UTC)\n<code>/digest quiet HH-HH|off</code> — quiet hours in UTC\n<code>/digest status</code> — current schedule\n<code>/digest off</code> — disable" => {
            Some(
                "使い方:\n<code>/digest daily|weekly</code> — 有効化 (既定は 09:00 UTC)\n<code>/digest quiet HH-HH|off</code> — UTC の静寂時間\n<code>/digest status</code> — 現在の設定\n<code>/digest off</code> — 無効化",
            )
        }
        "✅ {period} digest enabled. Next: <b>{next}</b> UTC." => {
            Some("✅ {period} ダイジェストを有効にしました。次回: <b>{next}</b> UTC。")
        }
        "🛑 Digest disabled." => Some("🛑 ダイジェストを無効にしました。"),
        "🌙 Quiet hours: <b>{window}</b> UTC." => Some("🌙 静寂時間: <b>{window}</b> UTC。"),
        "📅 Digest: <b>{state}</b>\nPeriod: {period}\nNext: {next} UTC\nQuiet hours: {quiet} UTC" => {
            Some(
                "📅 ダイジェスト: <b>{state}</b>\n期間: {period}\n次回: {next} UTC\n静寂時間: {quiet} UTC",
            )
        }
        "No digest is enabled. Start with <code>/digest daily</code>." => Some(
            "ダイジェストは有効ではありません。まず <code>/digest daily</code> を実行してください。",
        ),
        "none" => Some("なし"),
        "daily" => Some("毎日"),
        "weekly" => Some("毎週"),
        "📊 Your digest" => Some("📊 あなたのダイジェスト"),
        "Tracks" => Some("曲数"),
        "Top tracks" => Some("トップ曲"),
        "🎵 Your albums" => Some("🎵 あなたのアルバム"),
        "Library is empty — save an album with the 💾 button under a delivered album" => Some(
            "ライブラリは空です。送信されたアルバムの下の 💾 ボタンでアルバムを保存してください",
        ),
        "💾 Save album" => Some("💾 アルバムを保存"),
        "🗑 Remove" => Some("🗑 削除"),
        "Saved" => Some("保存しました"),
        "Already saved" => Some("すでに保存済みです"),
        "Removed from library" => Some("ライブラリから削除しました"),
        "🗜 Packing album…" => Some("🗜 アルバムをパッジージ中…"),
        "Packing failed: no track could be downloaded" => {
            Some("パッジージに失敗しました。ダウンロードできた曲がありません")
        }
        "🧹 Auto-delete" => Some("🧹 自動削除"),
        "Auto-delete off" => Some("自動削除はオフです"),
        "1 hour" => Some("1 時間"),
        "6 hours" => Some("6 時間"),
        "12 hours" => Some("12 時間"),
        "24 hours" => Some("24 時間"),
        "The bot deletes its own audio messages after this time (max 48 h). Applies only to messages sent after enabling." => {
            Some(
                "ボットはこの時間が経過すると自分の音声メッセージを削除します（最大48時間）。有効化後に送信されたメッセージにのみ適用されます。",
            )
        }
        "Reply to an audio file with /recognize" => {
            Some("音声ファイルに返信して /recognize を送信してください")
        }
        "Recognition is not configured on this server" => {
            Some("このサーバーでは認詳機能が設定されていません")
        }
        "🔍 Listening…" => Some("🔍 聞き取り中…"),
        "Could not identify this track" => Some("この曲を特定できませんでした"),
        "⬇ Download as archive" => Some("⬇ アーカイブでダウンロード"),
        "Auto-delete: {n} hours" => Some("自動削除: {n} 時間"),
        "Set: {n} hours" => Some("設定しました: {n} 時間"),
        "≈ {n} min" => Some("≈ {n} 分"),
        "≈ {n} sec" => Some("≈ {n} 秒"),
        "Album is too large to pack (limit {n} MB)" => {
            Some("アルバムが大きすぎてパッジージできません（上限 {n} MB）")
        }
        "📦 {album} — {n} tracks" => Some("📦 {album} — {n} 曲"),
        "Looks like: {artist} — {title}" => Some("推定: {artist} — {title}"),
        "💿 {album} · {year}" => Some("💿 {album} · {year}"),
        "⚠ {n} lines could not be resolved and were skipped" => {
            Some("⚠ {n} 行を解決できず、スキップしました")
        }
        // ---- 3.0.0: /recs and /pod ----
        "/recs — personalized picks from your listening history" => {
            Some("/recs — 再生履歴に基づくパーソナライズされたおすすめ")
        }
        "🎯 <b>Recommended for you</b>" => Some("🎯 <b>あなたへのおすすめ</b>"),
        "Popular with listeners" => Some("リスナーに人気"),
        "Based on {n} listens" => Some("{n} 回の再生に基づく"),
        "🌱 Nothing to recommend yet — play a few tracks first." => {
            Some("🌱 まだおすすめがありません — まずは何曲か再生してみてください。")
        }
        "Usage:\n<code>/pod &lt;RSS/Atom URL&gt;</code> — subscribe in this chat\n<code>/pod list</code> — feeds in this chat\n<code>/pod del &lt;n&gt;</code> — unsubscribe by number" => {
            Some(
                "使い方：\n<code>/pod &lt;RSS/Atom URL&gt;</code> — このチャットで購読\n<code>/pod list</code> — このチャットのフィード\n<code>/pod del &lt;n&gt;</code> — 番号で購読解除",
            )
        }
        "✅ Subscribed to <b>{title}</b>. New episodes will arrive here." => {
            Some("✅ <b>{title}</b> を購読しました。新しいエピソードはここに届きます。")
        }
        "You are already subscribed to this feed in this chat." => {
            Some("このチャットではこのフィードをすでに購読しています。")
        }
        "😕 Could not read that feed. Check the URL and try again." => {
            Some("😕 このフィードを読み込めませんでした。URLを確認して再試行してください。")
        }
        "You can subscribe to at most 10 feeds." => Some("購読できるのは最大10件までです。"),
        "The bot is at its feed limit right now. Try again later." => {
            Some("ボットは現在フィード数の上限に達しています。しばらくしてから再試行してください。")
        }
        "No podcast subscriptions in this chat. Add one with <code>/pod &lt;URL&gt;</code>." => {
            Some(
                "このチャットにはポッドキャストの購読がありません。<code>/pod &lt;URL&gt;</code> で追加してください。",
            )
        }
        "🎙 Podcasts in this chat:" => Some("🎙 このチャットのポッドキャスト："),
        "🗑 Unsubscribed from <b>{title}</b>." => Some("🗑 <b>{title}</b> の購読を解除しました。"),
        "Use a number from <code>/pod list</code>." => {
            Some("<code>/pod list</code> の番号を指定してください。")
        }
        "🎙 <b>{feed_title}</b> · {n} new episode(s)" => {
            Some("🎙 <b>{feed_title}</b> · 新しいエピソード {n} 件")
        }
        "🛑 Feed <b>{title}</b> stopped responding and was disabled. Remove it with /pod del." => {
            Some(
                "🛑 フィード <b>{title}</b> が応答しなくなったため無効化されました。/pod del で削除してください。",
            )
        }
        "👋 Hi! Bot is disabled by default in groups. An admin can enable it with:\n/groupmode on\n\nOnce enabled, commands (like /trk, /alb) and automatic music links (Spotify, YouTube, Deezer, SoundCloud, Apple Music, Bandcamp) will work here." => {
            Some(
                "👋 こんにちは！グループではボットは既定で無効になっています。管理者は次のコマンドで有効にできます：\n/groupmode on\n\n有効にすると、コマンド（/trk、/alb など）と音楽リンクの自動検出（Spotify、YouTube、Deezer、SoundCloud、Apple Music、Bandcamp）がここで使えるようになります。",
            )
        }
        "ℹ️ /groupmode only works in groups." => {
            Some("ℹ️ /groupmode はグループでのみ使用できます。")
        }
        "\n/recs — personalized picks\n/pod &lt;RSS URL&gt; | list | del &lt;n&gt; — podcast feeds in this chat" => {
            Some(
                "\n/recs — パーソナライズおすすめ\n/pod &lt;RSS URL&gt; | list | del &lt;n&gt; — このチャットのポッドキャスト",
            )
        }
        "\n/trk &lt;name or link&gt; — find and download a track (works in groups too)" => {
            Some("\n/trk &lt;曲名またはリンク&gt; — 曲を検索・ダウンロード（グループでも利用可）")
        }
        "Usage: /trk &lt;track name or link&gt;\nExample: /trk Candlemass Solitude" => {
            Some("使い方: /trk &lt;曲名またはリンク&gt;\n例: /trk Candlemass Solitude")
        }
        _ => None,
    }
}
