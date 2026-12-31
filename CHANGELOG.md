# Changelog

Readable release history for Accessible IPTV Client, newest first. When
adjacent releases were part of the same fix stream, they are combined with a
version range such as `0.2.2-0.2.3`. Each release's section below is its
Forgejo release note, taken from this file by the release workflow.

## Unreleased

- Chromecast support uses a library that is still maintained, which also brings newer encryption and message libraries with security fixes.
- The programme guide no longer fails to open when two parts of the app update an older guide database at the same time.

## 0.4.77

- Fix a crash on Linux when the app closes while its tray icon is in use.

## 0.4.76

- Library updates under the hood, including a new version of the library behind the Linux tray icon. The tray menu and its actions work exactly as before.

## 0.4.75

- A guide with a broken programme time no longer stops the whole guide import.
- A Stalker Portal login that failed once is tried again, instead of failing until the app restarts.
- Stream headers separated by "&", the way Kodi playlists write them, are read as separate headers.

## 0.4.74

- Fix the Linux tray icon so it can be opened from the keyboard (Enter and the context menu now work, as with Telegram and Discord).

## 0.4.73

- In the Microsoft Store copy, checking for updates opens the Store's updates page, because the Store installs its updates. Before, the update could be downloaded but never installed. Copies from the website update themselves as before.

## 0.4.72

- Accessible multi-band equalizer (Tibor Hermann's second PR #217 proposal, after subtitles). In the player window, Playback > Equalizer opens a dialog with an Enable equalizer switch, a Preset choice (Flat, Bass boost, Treble boost, Vocal clarity, Classical, Rock, Pop, Dance, Soft, Headphones, and Custom), a Preamp slider, and ten band sliders from 60 Hz to 16 kHz. Arrow keys adjust the focused slider by one decibel, from -20 to +20, and every slider announces its band and value. Changes preview live while you listen; choosing a preset switches the equalizer on, moving a slider turns the preset into Custom, and Reset returns every slider to zero. OK saves the settings; Cancel, or Escape, restores the settings the dialog opened with, live as well as saved. The equalizer works with both built-in engines: libVLC's native equalizer under VLC, and an audio filter chain under MPV, applied before each load and live from the dialog. Disabled or flat settings insert no filter. If the basic player is in use, or the engine refuses the settings, the dialog and the player status line say so instead of claiming success; the settings are still saved and apply when VLC or MPV plays. The new strings are translated into Hungarian; other languages show them in English until their catalogues catch up.
- Fixed: six Playback menu items never ran their commands in v0.4.71. Mute / Unmute, Find Text in Recording Subtitles, Recording Playback Speed, Normal Speed, Save Subtitle Transcript and Save Recording Excerpt carried menu ids inside the range the new audio-track dispatch checks first, so choosing any of them was read as an audio-track selection instead. The items now carry ids outside both dynamic track ranges, and a unit test guards every Playback menu id against the ranges.

## 0.4.71

- The MPV built-in engine now handles subtitle and audio tracks the way VLC does (Tibor Hermann's follow-up proposals on PR #217, subtitles first). When a channel plays through MPV, the Subtitles menu lists the embedded subtitle tracks with an Off choice, the Audio Track menu and the player's track list offer the audio tracks, your saved audio-track preference is applied, and selections are announced on the player status line the same way as under VLC. Subtitle Timing (Ctrl+Shift+T) works under MPV too, shifting subtitle display and speech by the chosen delay. A track change is only reported once the engine confirms it took effect; a selection the engine refuses is reported as unavailable instead of announced as done. Seeking under MPV is still not there yet. VLC stays the default and is unchanged.
- Fixed: the player's Audio Track and Subtitles menus never filled in, under either engine. The refresh code looked the submenus up by their old positions in the Playback menu, and the menu has grown since those positions were chosen, so every refresh silently found nothing; the submenus are now found by the item ids they carry. A subtitle selection also no longer rebuilds the submenu while its own click is still being processed, which could crash the app when the menu was driven programmatically.

## 0.4.70

- Settings backup passwords now say which password they mean, and the User Guide window works the way its own text describes (both reported by Tibor Hermann, 2026-12-18). Export asks you to create a new password for the exported backup, import first explains the verified encrypted recovery copy and asks for a new password for that copy, and only then asks for the existing password of the backup being imported; the three prompts are distinct and localized, including Hungarian, an empty or mismatched entry explains itself and asks again instead of abandoning the workflow, and cancelling at any point leaves your settings unchanged. The guide window now lays Topics and the guide text out side by side with the text taking three quarters of the width, wraps at a readable width with a sensible minimum window size, and follows the documented keyboard: arrowing through Topics moves the text without taking focus, Enter or double-click goes into the text, Ctrl+F goes to Find, Enter in Find or the Find Next button and F3 walk matches from where you are (Shift+F3 walks backwards, wrapping at either end), F1 returns to "Using this guide", a Close button sits after Find Next, returning to Topics selects the section you are reading, and reopening the guide restores your reading position. On Windows the guide text uses the rich edit control, so section and Find jumps land on the exact character instead of drifting earlier by one character per preceding line.

## 0.4.69

- Hungarian interface translation is updated and completed (Tibor Hermann's PR #218), and two localization bugs he reported are fixed. Menu items with a customized keyboard shortcut now show their translated label instead of falling back to English, because the label is translated before the shortcut is appended. Status messages that name a value (a source that could not be loaded, the basic-player fallback notice, download finished, failed or ended early, and the account check) now follow the interface language too, because their templates are translated before the value is filled in.

## 0.4.68

- Hungarian What's New text is complete: three older responsiveness bullets that every other shipped language already had are now translated into Hungarian as well, so What's New no longer falls back to English for those entries when the interface language is Hungarian. Nothing else changes from 0.4.67.

## 0.4.67

- The experimental MPV built-in engine now works on Linux and Mac as well as Windows. On Linux with an X11 session the picture appears embedded in the player window, in the same place VLC's video appears; on Wayland and on Mac the picture is drawn into the player window's video area through MPV's render interface. MPV still needs a libmpv library provided by your system: on Mac, installing mpv with Homebrew provides one, and on Linux your distribution's libmpv package (for example libmpv2 on Debian and Ubuntu) provides one; the app does not bundle one. If MPV is chosen but no usable libmpv is present, playback still stops with a clear message instead of silently switching engines, and choosing VLC is unchanged. Audio track selection and seeking under MPV are still not there yet. The design is Tibor Hermann's spec 0008, proposed in issue #126; verified live on Mac with libmpv 0.42 and on Linux with the distribution libmpv.

## 0.4.66

- The experimental MPV built-in engine now shows video. On Windows, when a channel plays through MPV, the picture appears embedded in the player window, in the same place VLC's video appears; in the first MPV release (0.4.65) MPV played sound only. MPV still needs a libmpv library provided by your system (an MPV for Windows install provides one, and a libmpv-2.dll beside the program works too); the app does not bundle one. If MPV is chosen but no usable libmpv is present, playback still stops with a clear message instead of silently switching engines, and choosing VLC is unchanged. Audio track selection and seeking under MPV are still not there yet. The design is Tibor Hermann's spec 0008, proposed in issue #126; this release adds the embedded-video step of that spec, verified live on Windows with libmpv 0.42.

## 0.4.65

- An experimental second built-in playback engine: MPV. Options now has a Built-in Playback Engine submenu where you can choose MPV (experimental) instead of VLC (default); the choice takes effect on the next channel you play and never interrupts the one playing now. This first step is for Windows and covers audio and direct HTTP streams, and it needs libmpv installed on your system (the app does not bundle one; an MPV for Windows install provides the library). If MPV is chosen but cannot be used on your machine, playback stops with a clear message saying why instead of silently switching to another engine. Pause, volume and mute work through MPV; audio track selection, seeking and embedded video under MPV are not there yet, and the menus and commands say so where they apply. VLC stays the default and is unchanged. The design is Tibor Hermann's spec 0008, proposed in issue #126.

## 0.4.64

- Five fixes for macOS and for servers that use certificates from your operating system. Playlists, guides and streams whose certificate chains to a root your operating system trusts (an employer's or a provider's own authority, for example) now load instead of failing as unreadable: every HTTP request the app makes now trusts the system roots alongside the bundled Mozilla roots, with certificate and hostname checking fully on. On macOS, settings now live in ~/Library/Application Support/AccessibleIPTVClient instead of beside the program inside the app bundle or in ~/.config; an existing settings file is copied there on first run (the old copy is left untouched, and nothing already in the new place is ever overwritten), and settings saved in the old places are still found. Clicking the Dock icon while the window is hidden now brings the window back. MPV is found on macOS: a configured custom player path is used exactly as set, otherwise the app looks on your PATH, in the Homebrew locations, and inside the mpv.app bundle in /Applications or ~/Applications, and the MPV subtitle session uses the same lookup. And the Categories tree on macOS now uses the same data-view tree as on Linux, so VoiceOver reads the category names as you move through it.

## 0.4.63

- Built-in playback on Linux could not start at all in the packaged app: the release bundle was missing libVLC's window video-output plugins (Debian ships them in a separate package the build did not install), so a channel sat at "Opening…" with its seek position at zero while external VLC played the same stream. The bundle now includes them. Playback state changes are also spoken at the important level (they were gated out by the default announcement level) and the player title follows the state instead of staying at the Opening text. Go to Channel Number now plays the channel it finds, like the Python client, instead of only selecting it, and built-in plays record into the recent-channels history at launch, so Previous Channel works even when the engine confirmation is slow or never arrives. The View menu's Live check follows the window back when the Video on Demand window is closed with Escape. EPG Manager rows mask passwords in source addresses, including the query-parameter form Dispatcharr uses, so reading the list never speaks a password. Duplicated mnemonics in the Channel EPG dialog and the player now have distinct letters, and What's New starts at the current version again. Two release-gate test flakes are fixed at the root: the Sonos cast test now serves pooled keep-alive connections properly, and the recording success test no longer races concurrent process creation on Windows. Two findings from the Linux drive needed no code change: first Escape in a GTK file dialog's name entry clears the entry (standard GTK, second Escape cancels, same as the Python client), and the first Down after opening a menu with F10 could not be reproduced once Linda's own speech wedge cleared.

## 0.4.62

- The same fixes as 0.4.61, which was never published: its Windows release gate failed on a flaky Sonos cast test whose loopback server counted empty pooled connections as calls. The test now closes each connection after its response and ignores connections that never sent a request. Nothing else changes from 0.4.61.

## 0.4.61

- Fixes found by driving every menu, context menu, dialog and stream with NVDA in a Linux test session. Some Media Player menu choices and the language choices shared numeric ids with other menu items, so opening Guide by Time, Saved Searches or Report an issue could silently switch the media player or the language instead; the colliding ids now sit in their own ranges. A search that matches no channels no longer strands keyboard focus outside the channel list on Linux, where the list lost focus each time its row count went to zero, most visibly when the empty guide search finished after the results. And the Channel EPG window now closes on Escape like every other list window. Built-in playback on Linux in that test session still sat at "Opening…" with its seek position at zero while the stream connection stayed open, even though external VLC played the same channel; that is recorded here as an open problem, not a fix.

## 0.4.60

- Fixes the macOS release build: the guide import lock's recycled-process check read `/proc`, which macOS does not have, so a stale lock whose pid had been reused was never reclaimed there and the release gate failed its test. The check now reads the process's elapsed time from `ps` off Linux, the same way it already worked on Windows and Linux. Nothing else changes from 0.4.59, which was never published.

## 0.4.59

Search, category and arrow-key lag on large playlists is fixed. Searching used to freeze the window after the results arrived, because refreshing the Categories tree rescanned the whole catalogue once per category just to print each branch's channel count; with hundreds of categories over hundreds of thousands of channels that took seconds on the window thread, on every search. Arrowing through Categories paid a similar walk of the whole tree per step, and arrowing through Channels re-ran the guide matcher for every row. The category list, its counts and each category's rows now come from the background navigation index (with the counts and favorite rows cached per playlist until it is ready), a tree selection resolves through a map recorded when the tree was built, and the highlighted channel's guide comes from the matches the background guide refresh already computed. Measured on a 200,000-channel, 605-category test list: the counts refresh went from 7.2 seconds to under a millisecond once warm, and switching categories went from about 11 ms to microseconds. Guide matching also got faster underneath: candidates are prepared once per guide channel instead of per pair, guide index building no longer scans buckets as it grows, a guide database in the Python client's shape converts on open, and an import lock left by a reused process id is reclaimed instead of blocking.

## 0.4.58

The AirPlay release from the v1.152.14 parity audit (issue #216, Slice C), completing the three-slice rollout. AirPlay receivers are now found and offered in the Cast list, and audio plays to them over RAOP: the same audio-only AirPlay the Python client provides through pyatv, with the same scan rule, so a receiver that requires pairing or a password is not listed, because neither client has a pairing flow. Playback runs the full RAOP session with encrypted audio, the receiver volume follows yours while a session is live, and stopping tears the session down cleanly. AirPlay takes its place in the existing Connect workflow alongside Chromecast, Kodi, Sonos, UPnP and Roku. As with the earlier slices, receiver evidence is from synthetic fixtures; trying it against your own AirPlay hardware is the remaining real-world check.

## 0.4.57

The casting release from the v1.152.14 parity audit (issue #216, Slice B). Casting now has a Connect step: choose a receiver once, then pressing Enter on a channel sends it to that receiver, switching channels on the receiver instead of starting a second stream on the computer, and your local playback is only handed over once the receiver confirms it is playing. Kodi receivers are discovered and controlled, Sonos speakers are found natively with grouping and volume, and speakers receive the MP3 audio route automatically. What a cast offers a receiver is decided by a short probe of the stream itself rather than a guess from the address, so an address with no file extension is no longer mistaken for audio. Chromecast playback tries the stream directly, then through a relay, and a receiver whose picture freezes gets a recovery attempt instead of sitting silent. MPV playback gets its own private subtitle connection per launch, and subtitles are spoken during MPV playback the same way they are in the built-in player. AirPlay follows in the next slice.

## 0.4.56

The parity release from the v1.152.14 audit (issue #216, Slice A). The app now carries its own FFmpeg in every package, so recording, archive downloads, clips and subtitle extraction work on a clean install with nothing else added. Live playback recovers the way the Python client does: repeated short stalls are recognised as choppy playback and restarted, a stream that stops on its own is restarted, and the playback cache only grows for the stalls that call for it, never after an ordinary stop or a segment rollover. Continue Watching finds a saved Xtream movie or episode again after a restart even when it is not in the loaded list, resolving it through the provider in the background. Scheduled recordings and reminders saved in the per-user folder are found again from a portable copy, and if two stores disagree you are told instead of either being overwritten. On Windows, Automatic language now follows the Windows display language. Saved Programme Searches has its own help topic in every language, so F1 lands on the right section. Subtitle files in older encodings decode in your language's codepage with the full set of named entities, and control names such as Stream URL and Programme Guide are translated. Settings backup export runs in the background and is safe when two exports target the same file, restores sync durably on Linux and macOS, reminder Open Channel no longer freezes the window on large lists, and an update install now waits until recordings and downloads have finished instead of cutting them off. Casting and the MPV subtitle session follow in the next slices.

## 0.4.55

Recording, casting, playlist and VOD fixes from the Python client's latest update. A recording result that arrives after the stop deadline now replaces the temporary stop-timed-out failure instead of being lost, and a scheduler-side failure to start can no longer overwrite a recording you already cancelled. Starting a new cast protects it from the previous one: a late answer from an earlier cast can neither stop nor replace the cast you started last. Catch-up archive offsets now shift the whole window or not at all, so a broken offset value can no longer produce a wrong archive address. Stalker favourites and history tell same-name channels from one portal apart by their portal identity, and favourites saved by older versions still match safely. A playlist category literally named All Channels or Favorites no longer collides with the built-in categories. VOD series and movies from different playlists stay apart even when they share a name or an address, repeated VOD names are told apart in the list, provider guides are tracked per account so one account's failed refresh leaves the others' guides in place, and Find in a Turkish user guide now lands on the right text.

## 0.4.54

- Fixes the release build: two functions that grew with the PR #55 port crossed the project's clippy line limit, so the 0.4.53 release run failed its gate and was never published. No behaviour changes from 0.4.53.

## 0.4.53

- Recording, shutdown and reminder fixes from the Python client's PR #55: shutdown-after-recordings arms for the current run only and only when the setting actually saves, with a plain error when it cannot; catch-up downloads are judged against the unpadded programme length and keep their partial file when a retry starts a fresh capture; the recording library keeps a title the user saved for the same file, and rename and trash work from the current index entry; reminder alert answers apply only to the reminder that was shown; saved searches scoped to one exact stream variant carry that selector through to playback; a failed download's explanation leads with the recording log's first error line.

## 0.4.52

- Fixes the Windows build: the recording-library restore stamp check used the still-unstable `volume_serial_number`/`file_index` metadata accessors. Windows now uses the size-plus-modification-time identity, like other platforms without a device/inode pair.

## 0.4.51

Recording, subtitle, guide and account fixes from the Python client's latest updates. Shutting down after recordings now waits for recordings that are still finishing and for catch-up downloads being prepared, and re-checks before asking the system to shut down, so a recording that starts during the countdown no longer loses to the shutdown. A catch-up download that finishes without a usable file now says so plainly instead of failing silently. Seeks now verify against the media clock with a tolerance that fits the distance moved. Hungarian subtitles in Windows-1250 files now decode with the right accented letters when the app language is Hungarian. A settings backup in another language now stages by its real size, so a backup the Python client accepts is no longer refused here. An Xtream account whose server reports no expiry date now says so instead of claiming it never expires. Catch-up windows now handle unusable day counts, weekly recordings survive the autumn clock change, restoring a recording from the trash now checks the file at every step and keeps the library index intact when another file is already there, and recording titles that look like web addresses are kept as titles. Settings backups also accept older numeric recording ids and restore the rest of the schedule when one recording's next occurrence cannot be computed.

## 0.4.49

The Linux package now runs on Debian 13, Fedora 45 and newer distributions:

- It is built on Debian 13, so it needs glibc 2.41 or newer. The previous package was built on Ubuntu 26.04, needed glibc 2.43, and did not start on Debian 13.
- It no longer links Ubuntu's JPEG, TIFF and GStreamer player libraries, which other distributions name differently or do not install.
- The bundled player engine now carries the ffmpeg and codec libraries its plugins need, in a `lib` folder beside it, so playback no longer depends on which ffmpeg version the system has.

## 0.4.48

Guide import hardening ported from the Python client's PR #52:

- Only channel and programme elements that are direct children of the guide's root are imported now, and only a record's direct children are read as its fields. Nested extension metadata reusing those element names can no longer rename a channel, replace a programme, or make a source with no real channel definitions count as loaded.

## 0.4.47

Hungarian polish ported from the Python client's PR #51:

- The two partial guide import messages (the "Partial EPG Import" caption and the loaded-sources report) take Tibor's revised Hungarian wording.
- The Hungarian user guide gains a paragraph in the guide-import section explaining what a partial import reports and that a source which fails to load keeps its previously stored data.

## 0.4.46

Data preservation fixes ported from the Python client's PR #50:

- A finished download no longer overwrites a file created at its destination during the download: publication is exclusive, the other file is preserved, and the download is kept and reported at its temporary path.
- An out-of-range number in the settings file (such as 1e309) recovers just the affected setting — an invalid announcement level returns to its default — instead of the whole file being set aside as corrupt.
- Saved playlist and guide source lists are normalized whenever settings load or save: valid entries keep their order, invalid entries and wrong-type containers are cleaned out.
- The legacy encrypted backup export checks the final encrypted size against the backup limit, so an accepted backup can always be restored.

## 0.4.45

- The user guide catches up with the program. It now documents Skip This Occurrence, Repeat on Weekdays, Padding for This Recording and Find Another Airing in Scheduled Recordings; View > Assign Programme Guide; exporting and importing favourite lists; and Help > Report an issue. Review Guide Changes, Pause Recording Rule, Export Selected Recordings to Calendar, Recording Conflicts and Recording Problem Times were already covered and are unchanged.
- The casting section no longer claims Chromecast is not supported: Chromecast casting has worked since 0.4.18. The guide now lists Chromecast and other Google Cast devices, DLNA and UPnP renderers, Sonos speakers, Roku players and Kodi, and notes that AirPlay is the unsupported one.
- All 14 guide languages carry the new sections.

## 0.4.44

Guide, recording and playback fixes from the Python client:

- Automatic guide imports now arrive on schedule even while the window sits in the tray, and a failed freshness check no longer triggers an import on a guess.
- A gzipped guide download that resumes after an interruption validates the server's byte range before appending and is verified to the end of the file, so two different copies can never be spliced together; a failed verification starts the download clean.
- Deleting a saved position in Continue Watching while that item is playing no longer lets the position silently come back at the next checkpoint.
- A stopped channel keeps counting against its provider's connection limit until the playback engine has fully stopped, so a replacement stream is never refused — or admitted — against a connection that is still closing.
- Media probes are owned per attempt: a slow probe can no longer remove its replacement's registration or publish a stale classification, and no probe starts while the app is closing.
- Right-clicking a row in Scheduled Recordings selects the row (or keeps the multi-row selection the click lands inside) before the context menu opens.
- Opening the recordings folder no longer freezes the window when the folder sits on an offline network share, and an invalid saved recordings-folder value counts as unset instead of breaking the folder actions.

## 0.4.43

- Recording, playback and schedule regressions fixed, matching the Python client's v1.152.6 (PR #48): a failed recording-schedule save now warns once and keeps retrying in the background instead of silently losing the schedule; settings backup validation rejects a job with an invalid pause period, like loading does.
- Guide imports are honest about partial results: the freshness stamp only advances when every EPG source loaded, a hand-run import reports "Partial EPG Import" with the counts, and automatic retries of the same sources wait five minutes after an incomplete attempt.
- Go to Channel Number asks which channel when the same number appears on several channels, with names disambiguated by group and numbered when they still collide.
- The Recording Library scans each folder on its own and shows each folder's recordings as soon as that folder lands — a slow network share no longer delays the rest; the controls stay usable while scanning, the status line says recordings are still loading, and re-filtering keeps the focused recording.
- Catch-up downloads refuse a duplicate while the same programme is still being prepared, settings import also waits for downloads being prepared, stuck media probes retire off the interface thread, and no new probe starts while a playback is being resolved.

## 0.4.42

- Hungarian polish (Python PR #47, by Tibor): the recording-workflow strings added in 0.4.41 and the Hungarian user guide are revised to match the Python client's v1.152.5 wording exactly.

## 0.4.41

- Scheduled Recordings can be filtered: Ctrl+F jumps to a title or channel search, and the view selector shows All, the Next 7 Days, Failed and Partial recordings, or Paused Recording Rules. The exit confirmation now names the next eligible recording when a rule is paused, and series scans are requested after a guide import, a pause change, or a repeat change, so new episodes are filled in promptly.
- Recordings > Recording Notifications... chooses how successful recording starts and finishes are reported: a dialog, a short announcement saved to Notification History, or history only. A recording that starts late or ends before its scheduled window is now reported as not covering the full scheduled time.
- The recording playback queue only removes an item once playback actually starts, and a player error stops the queue at that title with the entry kept for a retry. The queue editor gains Save Queue..., Load Saved Queue... and Delete Saved Queue..., storing the remaining recordings in order under a name.
- The player gains Save Subtitle Transcript... and, in the subtitle search results, multi-select with Go to Time... and Save Selected Subtitles.... Save Recording Excerpt... writes a range of a local recording to a new MKV in the background: mark a point inside the recording with a named bookmark, then pick the start and end from the bookmarks or the file boundaries. Stopping playback or loading other media cancels the export.
- Recording space checks now probe each drive in the background, so one stuck or disconnected drive cannot stall the checks for the others, and finished files are published without overwriting a file that arrived in the meantime. Stalker portal lookups run two at a time, so a newer selection is never stuck behind a stalled one.

## 0.4.40

- Hungarian localization polished to match the Python client (Python PR #45, shipped there as v1.152.3): 17 corrected message translations, including the pause-rule, reminder and exit messages.
- The user guide gains the recording help passages that arrived with the Python PR #44 changes in all 14 languages: Review Guide Changes, Find Text in Recording Subtitles and Recording Playback Speed, Pause Recording Rule and calendar export, the MP4/MKA format wording, and the report-issue Try Again / Copy Report note. The Hungarian guide carries the PR #45 polish on top.

## 0.4.39

- Recording rules can pause: Scheduled Recordings gains Pause Recording Rule..., with a first and last day, a Paused label while a rule sits in its pause, and Export Selected Recordings to Calendar... for upcoming recordings. Paused recordings no longer count against connection limits or conflicts, and the wake-up planner looks past the pause.
- Reminders follow the guide: Programme Reminders gains Review Guide Changes... and an opt-in notice after guide updates when a reminder's programme moved, with the same fingerprint matching recordings use. Favourites, saved searches and other airings now match Stalker channels by their portal identity, so a changed stream address no longer loses them.
- Exiting with recordings in progress names them and asks first, then lets them finish before the app closes instead of cutting them off; a recording stopped by exiting says so. The app no longer starts new recordings while it is closing.
- Stalker channels connect in the background: pressing play no longer waits on the portal, a failed connection shows a Playback Error box, and stopping or starting something else cancels a connection still in flight.
- The Recording Library scans each folder on its own worker, so switching folders answers straight away, and Play always plays a finished recording inside the app at its saved position instead of handing the file to an external player.
- The built-in player gains Recording Playback Speed... (0.75x to 2x) and Find Text in Recording Subtitles... for local recordings, in the Playback menu.
- Recording formats are named for what they contain: MP4 (original video, AAC audio) and MKA (all audio tracks, original encoding).
- If the browser cannot open a bug report, you can try again or copy the report text instead of losing it. Casting retries once when the network address it needs is not ready yet, and subtitle files read line breaks inside a cue as spaces.

## 0.4.38

- Help, Report an issue on GitHub asks for a title and a description in accessible dialogs, then opens GitHub's new issue page with both filled in and your Accessible IPTV Client version and system added. Sign in on GitHub and press Create.

## 0.4.37

- The player gains Mute/Unmute and an optional per-channel volume memory, plus Back/Forward 10 and 60 second seeks, Go to Time, and a Playback Time announcement on on-demand media.
- You can save named positions inside a recording and jump back to them, and choose which events the announcements speak for: Playback, Subtitles and Guide.
- Notification History lists the session's boxes with Details, Refresh, Copy and Clear. Reminders gain per-event switches, the Recording Library gains Export List to CSV, and Recordings gains a Connection Limits dialog.
- Favourite Lists manage up to 50 named lists of 2000 channels with portable export, import and relinking of missing channels.
- Programme Guide by Time shows what airs at any local time, with Programme Details, scheduling, reminders and calendar export. Recently Watched now resolves channels per playlist source, and Go to Channel Number understands the channels' own numbers.

## 0.4.36

- Scheduled Recordings now offers Weekday repeats, skipping one occurrence, extra time before and after, finding another airing, and checking what changed in the guide. Series rules skip episodes you already have, and recordings say when they were partly recorded or stopped by you.
- Backups now keep the whole setup: settings, scheduled recordings, reminders and searches, in the same file the Python client writes, so you can swap between them.
- View gains Assign Programme Guide: pin a channel to a guide entry, or go back to automatic matching, and every guide view follows the assignment. Guide entries that clash between sources stay separate instead of overwriting each other.
- A missed recording can be recovered from the channel archive. The app can keep the computer awake while recording and wake it for a scheduled recording, warn when the drive is running out of space, and save what you just watched as a clip.
- The player can now read subtitles built into a recording and step through its chapters. Recordings also gain a playback queue that starts at a problem time, and series can roll straight into the next episode after a short countdown.
- Reminders gain Remind Again in 5 Minutes, Remind at Programme Start, and Export to Calendar.

## 0.4.35

- Updated the desktop runtime and media-library dependencies. Release builds reuse compatible cached artifacts and use current packaging tools.

## 0.4.33

- When a stream cannot be recovered, the Stream Lost message now appears once. Before, closing it could open another one, over and over.

## 0.4.32

- The built-in player can now boost volume up to 200 percent for quiet streams: the slider, volume keys and mouse wheel all run to 200, matching the Python client.

## 0.4.31

- Help > About now has a separate link for each of GitHub, Forgejo, the projects site, Telegram and the full credits: Tab reaches each one and Enter or Space opens it.

## 0.4.30

- Help > About now lists the author, the GitHub and Forgejo pages, the projects site and the Telegram channel, and points to CREDITS.md for full credits.
- The README follows the shared layout and credits the libraries and upstream code the app uses.

## 0.4.29

- No more console windows. Every tool the app runs in the background (ffmpeg, the proxy lookup, the firewall rule, shutdown) now starts hidden. Before, a terminal window could open at startup and again every time you paused on a channel, taking the focus away from the app, which made moving around and switching back with Alt+Tab feel frozen.
- Search now waits for you. Typing in Search channels no longer refilters the whole channel list on every key. Press Enter to search and move to the channel list, or just leave the field with Tab, Shift+Tab or a click. Clear the field and leave it to see every channel again.
- Moving through the channel list does less work: the Episode description and Stream URL fields are only rewritten when their text actually changes, so your screen reader has fewer updates to process.

## 0.4.28

- Recordings > Recording Library lists finished recordings from up to 20 folders: search, filter by completion status, sort by date, title, duration or file size, play or resume, rename titles, move recordings to the recording trash and restore them. Active recordings are never listed, and every finished recording is indexed as it completes.
- The built-in player gains Playback > Previous Episode and Next Episode (Ctrl+PageUp and Ctrl+PageDown, configurable) and Playback > Subtitle Timing (Ctrl+Shift+T): the subtitle delay, up to ten minutes either way in milliseconds, applies to display and built-in subtitle speech for the current media and resets when new media starts.
- Scheduled Recordings gains Edit Times and Recording Conflicts. Overlaps are computed with schedule padding against the per-account recording connection limits; a new recording that would exceed a known account limit asks for confirmation with the overlapping recordings listed, and Recording Conflicts shows each overlap's channel, account and real recording window.
- Continue Watching gains a Type choice between Video on Demand and Recordings. Recording positions live in their own store, are checked against the recording library by exact file signature, and saves run in the background: a failed save leaves the saved positions untouched and says so.
- An Xtream account whose server rejects the saved credentials now reports an authentication failure instead of presenting an empty catalogue.
- Copied text now survives closing the app: every copy (stream URLs, account details, diagnostic information, recording problem times, EPG source URLs) goes through one helper that flushes the clipboard before closing it, the pattern already shipped in BlindRadio and BlindRSS-Rust.

## 0.4.26

- The About box links and the user guide's bug-report address now point to the project's Forgejo home, as the Python client's do; the old GitHub addresses no longer open. All three packages (Windows, Linux and macOS) are now built and published by the Forgejo release workflow.

## 0.4.25

- Updates now come from the project's Forgejo home instead of GitHub: Check for Updates, and the optional launch check in Options, ask the Forgejo release page for the newest version, and releases are published there from now on. The previous version still checked GitHub, so this one must be installed by hand; afterwards updates resume automatically from Forgejo. This release carries the Windows package.

## 0.4.24

- Category names are spoken again in the Categories tree. NVDA announced only “Categories, tree view” for every item and never the category itself, because naming the tree the way the newer interface library prefers had replaced the tree’s own accessibility with a stub that knows no items. The tree now takes its name the way the Python client does, so All Channels, Favorites and every playlist category are read aloud with their position and level as you move through them. The tree also gains the expand buttons and root lines the Python tree shows.

## 0.4.23

- Translations now run on patois, the gettext library that translates Paperback: the catalogues for all 13 languages are compiled into the program itself instead of travelling as a folder of files beside it, and the standard dialogs’ own strings now follow the app’s language too. Same translations, same language menu, same best-fit choice for your system language.

## 0.4.22

- Release notes are now written for people, in this file, and the GitHub release page shows them. Every past release's notes have been filled in the same way, back to the first one. The release process now refuses to publish a version whose changelog section is missing, so an empty release page cannot ship again.

## 0.4.21

- Escape now closes windows, as it always did in the Python app: every list window (What’s on Now, Continue Watching, Recently Watched, Reminders, Account Info, Downloads, the programme guide and more), the Playlist and EPG managers, the account form, Scheduled Recordings, Recording Conflicts, the Reminder, VOD, Cast, Audio Preferences, Shutdown Countdown and User Guide windows all hide on Escape, and the hand-built dialogs (sliders, Recording Problem Times, About, Custom Player, Resume) cancel on Escape. Before, Escape did nothing in any of them.

## 0.4.20

- This release stops the Windows console window from opening alongside the app: the program is now a proper Windows GUI application, like the Python client. Nothing else changes from 0.4.19.

## 0.4.19

- This release removes the Windows debugging-check dialogs for good. They were never app errors: the interface library was being built with its developer consistency checks switched on, so an internal check that a shipped build is supposed to skip could stop the app with a dialog (the menu check and the tree check in earlier versions were the same thing). The library is now built the way release builds are meant to be, with those checks compiled out, matching the Python client. Also fixed: switching the player into or out of fullscreen now settles its layout and focus just after the switch, as the Python client defers them.

## 0.4.18

- This release completes the second parity pass against the Python client. Chromecast casting works now: devices are found on your network, the channel plays through the cast proxy, the app asks before disconnecting, saved positions and local buffering are refused while casting, and a casting session counts against one-connection providers. Translations ship with the app: the Python client's catalogues and help guides in 14 languages are bundled, so a non-English system language now actually translates the interface and the guides. A new Account Info window finds your provider accounts, including accounts detected from playlist and channel addresses, and shows each account's status and limits, with Copy Details. Guide imports match Python: gzipped guides resume after an interruption, imports lock across app copies, an old guide database offers Python's repair prompt, and the import's start and finish are announced. Dialogs carry Python's explanations as readable text, the About box gains the community links, What Is Playing and Go to Channel answer the way Python's do, the category tree branches per playlist with an Other playlists branch and channel counts, Favorites messages match Python's, the player status line shows buffer, bitrate and volume in Python's format, audio track changes are spoken, and the mouse wheel over the player changes the volume. Recording formats now follow the selected channel's stream type, failed catch-up downloads retry and explain themselves, and message boxes that arrive while another is open now queue instead of stacking. The guide import lock also clears promptly on Windows and macOS when the copy of the app that held it has closed.

## 0.4.14

- This release keeps the window responsive while the saved guide loads, and brings more of the Python client's behaviour across. Channel details, series scans, guide search and What's on Now now read the saved guide on a background thread instead of freezing the window, and results that arrive after you have moved on are dropped instead of replacing what you are looking at. Guide matching now uses the Python client's scored matcher, so channels find their correct guide listings more reliably. Recordings gain the Python client's per-recording logs, outcome reports and Recording Problem Times view, and a failed download now explains the provider error in plain words instead of leaving a raw code.

## 0.4.13

- This release makes the built-in player's timers actually run, and stops decoding video when the player window is hidden. Reconnect, resume, subtitle speech and the sleep timer now work in the real app; they were silently dead in every earlier build. Hidden playback uses far less processing power (about 1.5 percent of one core instead of about 12), and pressing Enter while the player engine is still starting no longer freezes the window; playback begins when the engine is ready. Also fixed: two libVLC data layouts that could corrupt memory, and the release packages now bundle the newest VLC 3 release.

## 0.4.12

- This release adds VOD search and item details, and stops the window freezing during playback. In the VOD window, the new Search VOD field searches movies and series across every group: type a title and press Enter; each result row names its group and where it comes from, the status line says how many items matched, and clearing the search brings back the group you were browsing. The new Item details view shows the selected item's title, type, group, source, its guide description when one is available, and its stream address. Opening a series from the results and going back returns you to the same results with that series still selected. Also fixed: the guide information on channel rows now refreshes on a background thread instead of on the window itself, so alt-tabbing back into the app during playback answers right away instead of taking five to ten seconds, and a refreshed guide merges in much faster.

## 0.4.11

- This release makes startup and channel changes feel instant with a large guide. The channel rows used to freeze for several seconds after each playlist load, because refreshing the guide information on each row scanned the whole saved guide; it now looks at just the hours around the current time, the same way the Python client does. On a guide with about 800,000 programmes that step drops from about five seconds to a fraction of a second, so new channels are ready to use as soon as they appear.

## 0.4.10

- This release speeds up the programme guide and fixes a recording check. The guide now loads and refreshes as fast as the Python client or faster: on a large test guide, a first load dropped from about thirteen minutes to about two and a half, a refresh from about three minutes to about one, and opening the app with a guide already saved is instant instead of taking most of a minute. Recordings work again on non-English Windows systems: the free-space check before recording no longer depends on localized command output (thanks to Farhan Khan for that fix). And the player no longer logs a warning about a plugin-path option that current libVLC removed; it uses the mechanism libVLC supports now.

## 0.4.9

- This release refreshes everything under the hood: the cryptography, the guide parser, the database and the platform libraries are all at their newest released versions. Nothing changes on screen, and settings backups stay fully compatible; backups written by earlier versions still restore.

## 0.4.8

- Casting works with header-protected streams again. The built-in cast proxy now answers the HEAD requests casting devices send before playing, follows redirects so playlists resolve against the address they actually live at, and passes range and duration headers through, so casting devices can probe a stream properly. Streams that need a specific player identity now get the default one automatically. Thanks to Farhan Khan for the fix.

## 0.4.7

- Faster with big playlists and guides, and the last parity gaps closed. Large playlists now keep a background index, so switching playlists or categories and searching stay quick even with hundreds of thousands of channels, and the guide shown on each row refreshes almost instantly instead of re-checking every channel against the guide every minute. Scheduled Recordings has the right-click menu (Refresh, Cancel, Delete) like the Python client. The preferred audio track check now waits as long as the Python client does, so a slow stream is less likely to lose your saved track. Closing the app no longer waits on the player engine. The log file lives where the Python client puts it. And pressing F1 while a menu is open now opens the help for the menu item you are on.

## 0.4.6

- Fix: single-instance handover now works on Windows (the lock file is opened with the access Windows requires). Plus the Python parity catch-up. Guide sources saved by the Python client now load, the saved guide is there again after a restart, and search finds programmes as well as channels. Provider playlists keep their own channels separate, replace cleanly on refresh, and a failed refresh keeps the channels you had. Resume positions now read the Python client's bookmarks, so Continue Watching carries across. Recordings get unique file names, retries, destination space checks, and honest empty-recording reports; reminders and series recording match the Python dialogs. The app is single-instance (a second launch hands over to the running one), keeps a real log file under Help, checks for updates hourly, and F1 opens the help topic for the window you are in.

## 0.4.4

- Less talk, working keys. Controls no longer read out instructional sentences when you land on them — Categories, Search, and Channels announce their names, like the Python app, and the channel list no longer repeats the playlist status message every time you tab to it. Ctrl+Up and Ctrl+Down now only change the volume; they no longer move the channel or category selection at the same time. And the search field selects your whole query when you enter it, so typing replaces it, with Ctrl+A selecting all.

## 0.4.3

- Recording conflicts and safer imports. When a scheduled recording would take a provider connection your watching is using, the recording waits with its reason shown in Scheduled Recordings instead of cutting in; you choose there: keep watching and let it wait, stop playback and record, or cancel the recording. Waiting recordings start fairly, earliest first, when a connection frees. And importing settings now first saves a verified encrypted recovery copy of your current settings where you choose, under its own password, and refuses to run while recordings or downloads are active. The basic player (when libVLC is unavailable) also reports its state honestly now, and its menus no longer offer full-player-only controls.

## 0.4.2

- Reliability and subtitle speech. Playback now confirms before it counts as playing, and a failing stream retries inside one 30-second budget with a clear Stream lost message instead of spinning forever. Recordings that start late say so honestly, and cancelling a scheduled recording now stops its capture. Settings backups interchange with the Python client, verified both ways. Subtitles can now speak through an application voice on Windows (SAPI), not only through your screen reader: pick the backend, output device, volume, and speed under Options, Subtitle Speech, and if the chosen output device disappears, speech pauses until it returns or falls back to the system default, per the device policy.

## 0.4.1

- Less talk. Channel rows now carry the guide the way the Python app does — channel name first, then the current and next programmes after it — and moving through the list no longer speaks the guide out loud on every step; the description panel still fills in silently.

## 0.4.0

- Signed updates. Check for Updates now uses the ship-shape updater, the same signed updater as BlindRadio: update packages are cryptographically signed and verified before anything installs, then install and relaunch on their own (Windows and Linux; macOS opens the verified disk image for a manual install). Releases before this one can still update forward onto it.

## 0.3.4

- Fix: large playlists load promptly at startup. The playlist now loads first and the programme guide follows once it settles, instead of the two downloads racing; the guide database write no longer freezes the window; and the channel list says Loading playlist while a load is in flight instead of claiming no playlist is loaded.

## 0.3.3

- Fix: streams play again. The packages now bundle libVLC (the built-in player engine) beside the app on Windows, Linux, and macOS, so playback works with no separate VLC install. If libVLC still cannot load, pressing play now says so instead of failing silently.

## 0.3.2

- Fix: large playlists and guides now load. The HTTP library silently capped downloads at 10 MB, so a big provider playlist (for example a 28 MB, 115,000-channel list) failed to add and its EPG could never load. Playlist, EPG, Xtream, and Stalker fetches now take the full body.

## 0.3.1

- Fix: the Windows build no longer shows a wxWidgets debug dialog ("Can't expand/collapse hidden root node!") at startup or when the category list rebuilds. Nothing else changes from 0.3.0.

## 0.3.0

- Main window: the layout now matches the Python client exactly (Playlist view and Categories on the left; Search, Channels, description and Stream URL on the right), and the menu-less shortcuts from the Python client work here: Ctrl+Up/Down volume, Ctrl+Shift+R record, Ctrl+D favorite and the rest of the documented set.
- Player: a Playback menu in Python's order, a Sleep Timer with an optional volume fade-out, and an Audio Output Device dialog that lists the real libVLC devices (System default first) and applies the saved choice at playback start. Announcement levels now gate player speech exactly as Python's do (None, Errors only, Important events, Detailed status).
- Local Live Buffer: live TV in the built-in player can be buffered locally (off by default; set it up from the player's Playback menu), which enables pausing live TV, Rewind Live TV and Return to Live. A recording of a buffered channel reads the buffer instead of opening a second provider connection.
- Dialogs: What's on Now has its filter box with a program count; Continue Watching gains Check Availability, which re-resolves each saved position against the current playlists and reports Available or Unavailable per row. Settings backup and restore now use Python's password-protected encrypted format, so backups interchange with the Python client both ways.
- Menus and shell: the Media Player menu lists all 32 players the Python client offers, with its exact per-platform program lookup. The tray icon builds Python's popup fresh on every right-click (Restore, Player Controls, Stop Recording(s) while recording, Exit) and left-click restores the window. The Recordings menu's minimum-free-space reserve and schedule padding use Python's values.

## 0.2.0

- The window and menus move closer to the Python client: the Recordings menu, Help order and speech submenu match it, the shutdown countdown runs its full 60 seconds, and Stalker recordings resolve their streams and retry failures more reliably.

## 0.1.0

- First public release of the Rust client.
