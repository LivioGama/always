# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.16] - 2026-12-24

### Added
- **models:** new local model Cohere Transcribe 2 on Linux: the most accurate local model offered, 14 languages including English and German, detects the language by itself, and leaves out "um" and "uh". 1.3 GB download; runs on the graphics chip through Vulkan, otherwise on the processor. ([#249](https://github.com/LivioGama/always/pull/249))

### Changed
- **overlay:** the dots now move with your speaking level while the indicator says "Listening" and lie flat within about a tenth of a second of you going quiet, instead of looping on a fixed rhythm. The indicator itself appears, changes label and leaves exactly as before, and when the text is pasted does not move. ([#213](https://github.com/LivioGama/always/pull/213))

### Fixed
- **overlay:** with a streaming model, speaking again within 1.5 s of a dictation no longer makes the indicator vanish while you talk. A leftover timer that re-showed the final text hid whatever was on screen when it ran out; the final text is no longer re-shown, on any model. ([#213](https://github.com/LivioGama/always/pull/213))

### Security
- **deps:** `serde_json` is updated to 1.0.157, fixing a stack overflow on maliciously nested JSON and two unsafe-parsing bugs (RUSTSEC-2026-0649, RUSTSEC-2026-0650, RUSTSEC-2026-0659); the desktop app also gets a fixed `cookie` crate (RUSTSEC-2026-0594). ([#250](https://github.com/LivioGama/always/pull/250))

## [0.1.15] - 2026-11-28

### Added
- **models:** new local model Whistle (Cactus Compute): 17 MB, transcribes English, German, French, Spanish, Italian, Dutch and Polish offline in tens of milliseconds, with punctuation. macOS Apple Silicon only.

### Fixed
- **dictation:** a long dictation whose last part held no audio is no longer flagged as missing a part. Always used to send that empty tail to Groq, which refused it, so the dictation showed a "part lost" warning and auto-Enter was skipped although nothing was lost.
- **post-processing:** the Groq cleanup now also runs when a local speech model (such as Whistle) does the transcription, and fixes misheard words so each sentence makes sense in context. It no longer swaps a correctly heard glossary term for its misheard form ("infisical" became "physical"). With Groq post-processing on, each learned misheard form is sent to Groq once per entry that learns it to check whether it is an ordinary word ("physical"); such forms are then only corrected when the sentence is about the term. Forms still unchecked (no Groq key, or a failed check) are corrected everywhere, as before, unless they are on the built-in common-word list, which is always context-only; a saved verdict stays in `glossary.json` and applies in every mode, so after switching away from Groq the flagged forms remain context-only.
- **my voice:** a voice from a video you were watching no longer gets through as yours. After you dictated over the video, Always briefly treated that mix as your voice, so the video's speaker alone could pass the check and its words were typed.

## [0.1.14] - 2026-11-27

### Fixed
- **voice:** each microphone now keeps its own voiceprint, and Always switches to the right one when you change mic. Before, a voiceprint recorded on one mic rejected you on another (a studio mic vs the MacBook's built-in mic), so everything you said was silently dropped. When the live mic has no voiceprint yet, the menu bar says "My Voice not set up for <mic> — Record" instead of staying silent. An existing voiceprint is kept and claimed by the mic it keeps recognising you on. ([#235](https://github.com/LivioGama/always/pull/235))
- **voice:** the "Quieter voice" sample of My Voice can now be recorded on a laptop's built-in mic. Soft speech there was rarely recognised as speech, so the sample ran out its 45 seconds and failed with "not enough speech captured". ([#235](https://github.com/LivioGama/always/pull/235))

## [0.1.13] - 2026-11-25

### Fixed
- **settings:** a small Groq spend shows with more decimals (≈ $0.0048) instead of rounding to $0.00. ([#232](https://github.com/LivioGama/always/pull/232))
- **update:** on macOS, Install update reopens Always even when macOS refuses the first relaunch (LaunchServices error -600); before, Always could stay closed after updating. ([#232](https://github.com/LivioGama/always/pull/232))

## [0.1.12] - 2026-11-25

### Fixed
- **release:** the Windows build is pinned to Rust 1.99.1 because Rust 1.100 broke the ONNX Runtime DLL copy; 0.1.10 and 0.1.11 were tagged but never published for that reason, so this release carries their changes. ([#229](https://github.com/LivioGama/always/pull/229))

## [0.1.11] - 2026-11-25

### Security
- **deps:** the `url` crate is updated to 2.5.9, fixing a stack overflow on nested `blob:` URLs (RUSTSEC-2026-0592). ([#226](https://github.com/LivioGama/always/pull/226))

## [0.1.10] - 2026-11-25

### Added
- **settings:** on macOS, under the Groq API key, a bar shows how much of Groq's free daily allowance you have used today, or on a paid Groq plan the estimated spend so far today. ([#223](https://github.com/LivioGama/always/pull/223))

### Changed
- **settings:** on macOS the Models tab shows transcription engines and Postprocess modes as the same cards with a Use button, and the Groq API key only appears when Groq transcribes or cleans up. ([#223](https://github.com/LivioGama/always/pull/223))

### Fixed
- **settings:** Groq can be picked again as the Postprocess mode on macOS; it was hidden unless it was already selected. ([#223](https://github.com/LivioGama/always/pull/223))

## [0.1.9] - 2026-11-08

### Fixed
- **updates:** macOS now keeps Microphone, Accessibility and Input Monitoring permissions across updates, because every release is signed with the same certificate. Updating from 0.1.8 or earlier needs one last re-grant: remove Always from those lists and add it back. ([#204](https://github.com/LivioGama/always/pull/204))

## [0.1.8] - 2026-11-08

### Fixed
- **linux:** the desktop app's `.deb` installs next to the `always` CLI package again; 0.1.7 refused it because both packages claimed the same udev rule file, so Debian and Ubuntu desktops ended up without the app. ([#201](https://github.com/LivioGama/always/pull/201))

## [0.1.7] - 2026-11-08

### Added
- **cli:** `always test` checks the microphone, transcription and pasting one step at a time, and prints what it heard. ([#197](https://github.com/LivioGama/always/pull/197))

### Fixed
- **settings:** Apple Intelligence is only offered on macOS. ([#197](https://github.com/LivioGama/always/pull/197))
- **cli:** `always toggle-pause`, `toggle-auto-enter` and `get-state` now reach a daemon started by the desktop app. ([#197](https://github.com/LivioGama/always/pull/197))
- **dictation:** the offline fallback no longer uses a local model that cannot handle your language. ([#197](https://github.com/LivioGama/always/pull/197))
- **shortcuts:** global shortcuts work on GNOME Wayland, registered with the desktop automatically. ([#197](https://github.com/LivioGama/always/pull/197))
- **groq:** a key Groq rejects is no longer saved, on any platform. ([#197](https://github.com/LivioGama/always/pull/197))
- **install:** on Linux, the install command now also installs the desktop app (tray and Settings) in a graphical session. `ALWAYS_GUI=0` skips it. ([#197](https://github.com/LivioGama/always/pull/197))
- **update:** on macOS, Install update now quits Always, replaces it and reopens it, instead of hanging until you restarted the app yourself. ([#199](https://github.com/LivioGama/always/pull/199))
- **logs:** a microphone that cannot be opened no longer fills the disk; it is retried every 5 seconds and reported as a microphone problem instead of a network error. ([#197](https://github.com/LivioGama/always/pull/197))
- **microphone:** on Linux, Always now uses another working microphone when the system default cannot record. ([#197](https://github.com/LivioGama/always/pull/197))
- **my voice:** Record now works on Linux and Windows; the daemon used to drop the request. ([#197](https://github.com/LivioGama/always/pull/197))
- **onboarding:** a saved Groq key no longer looks gone when you return to the engine step. ([#197](https://github.com/LivioGama/always/pull/197))
- **tray:** added "Open Today's Log". ([#197](https://github.com/LivioGama/always/pull/197))
- **paste:** GNOME and KDE on Wayland paste through a built-in keyboard, without `ydotool`; packages install the clipboard tools and keyboard access. ([#197](https://github.com/LivioGama/always/pull/197))
- **shortcuts:** on Wayland, Settings and the setup tips now mention choosing an X11 session where one is available, since Always's own shortcuts work there. ([#197](https://github.com/LivioGama/always/pull/197))

## [0.1.6] - 2026-11-08

### Fixed
- **dictation:** Groq dictations no longer end with words you never said ("I'm going to go.", "I'm sorry.", "Oh.", "THE END OF THE END OF THE"). 0.1.4 stopped sending trailing silence to Whisper, which made it invent a closing phrase on about 1 in 6 dictations; the silence is sent again, and a separate final sentence that is one of these known phantoms is removed. ([#194](https://github.com/LivioGama/always/pull/194))

## [0.1.5] - 2026-11-06

### Fixed
- **reliability:** recorder startup failures no longer leave orphaned processes, and macOS updates preserve the installed app if staging or signature validation fails. ([#188](https://github.com/LivioGama/always/pull/188))

### Security
- **privacy:** transcript history and the opt-in transcript stream are owner-only on Unix, including rotated files and data created by earlier versions. ([#188](https://github.com/LivioGama/always/pull/188))

## [0.1.4] - 2026-11-06

### Fixed
- **dictation:** Groq transcription omits trailing frames VAD classified as silence; pause and end-of-utterance timing is unchanged. ([#184](https://github.com/LivioGama/always/pull/184))

## [0.1.3] - 2026-11-04

### Added
- **feature:** `always vocab extract [--path ROOT]` scans a project read-only and prints ranked candidate terms with occurrence counts, ready for vocabulary review. ([#174](https://github.com/LivioGama/always/pull/174))

### Changed
- **dev build:** Always Dev shows an orange menu bar icon and a "Development build" banner in the Settings sidebar, so it is never mistaken for the installed app. ([#167](https://github.com/LivioGama/always/pull/167))

### Fixed
- **parakeet:** Decode predicted token durations so stutters and cut-off words no longer turn into long runs of repeated text in Parakeet V2, V3, and Ultra dictation. ([#165](https://github.com/LivioGama/always/pull/165))
- **dictation:** Atomic glossary saves preserve the existing file permissions, keeping private vocabulary from becoming readable by other local users. ([#181](https://github.com/LivioGama/always/pull/181))
- **live typing:** a stutter ("the the") no longer appears as a long run of repeated words while you speak, or when you paste a held transcript with ⌃⌥V: the same cleanup the final text gets now runs first. ([#166](https://github.com/LivioGama/always/pull/166))
- **live typing:** the end of a dictation no longer appears two or three times in a busy app (seen in Claude Code during long sessions): the last words are now typed in small, spaced steps instead of one burst. ([#164](https://github.com/LivioGama/always/pull/164))
- **dictation:** Share chunk audio with retry storage instead of copying it, reducing temporary allocations while preserving failed-audio recovery. Keep glossary usage counts queued when saving fails, retry without repeated disk churn, and save atomically so a failed write cannot truncate the glossary. ([#179](https://github.com/LivioGama/always/pull/179))

## [0.1.2] - 2026-10-22

### Added
- **live typing:** opt-in: words appear in the focused app while you speak, and the final transcript corrects them in place (macOS and Linux). Turn it on in Settings › Behavior ("Type words while you speak") or with `always config set live_typing true`. ([#146](https://github.com/LivioGama/always/pull/146))
- **voice commands:** opt-in: say a phrase on its own ("press enter", or your own phrases) to press Return and send what you dictated, for chat apps and coding agents (macOS and Linux). Settings › Behavior › Auto-Enter. ([#147](https://github.com/LivioGama/always/pull/147))
- **desktop app:** `always-tauri --hidden` starts the Linux/Windows app in the tray with no window, for launching at login. ([#149](https://github.com/LivioGama/always/pull/149))
- **models:** Parakeet Ultra joins the local catalog: German and 24 more European languages as well as English, detected automatically, 637 MB, fully offline. ([#154](https://github.com/LivioGama/always/pull/154))
- **models:** when Groq's free daily quota runs out, Always offers a one-click switch to an on-device engine: a downloaded model, Apple's recognizer on macOS 26+, or a download that switches once installed (macOS and Linux). Settings also warns that live transcript with Groq uses about 5× more of the quota. ([#158](https://github.com/LivioGama/always/pull/158))
- **onboarding:** a new first step, "Choose Your Engine", sets up Groq (paste a key), downloads a first local model, or picks Apple on-device on macOS. The download keeps going while you grant permissions and Always switches to it once installed. The Linux onboarding now matches the macOS one. ([#158](https://github.com/LivioGama/always/pull/158))

### Changed
- **live typing:** with a fast local engine, words appear sooner: previews run as often as the engine allows (down to every 150 ms) instead of every 350 ms. ([#155](https://github.com/LivioGama/always/pull/155))

### Fixed
- **linux:** dictation works on Linux again: v0.1.1 failed every utterance with "Audio capture not supported on this platform". Pasting works on Wayland (wtype, then ydotool), the CLI reaches the systemd-started daemon, and `always model list|download|use` fetches and picks a local model on installs without the Settings app. ([#145](https://github.com/LivioGama/always/pull/145))
- **linux:** dictating into browser-based apps (Slack, Teams and Discord web apps, Electron apps) no longer sends the wrong keys, which made Slack leave the open conversation and typed nothing. ([#148](https://github.com/LivioGama/always/pull/148))
- **onboarding:** the Tips page shows the shortcuts you actually configured, and on Wayland, where Always cannot listen for keys, the command to bind for each. ([#150](https://github.com/LivioGama/always/pull/150))
- **desktop app:** Settings can be reopened from the tray after closing it, and the Linux tray is titled "Always". ([#151](https://github.com/LivioGama/always/pull/151))
- **desktop app:** the Linux/Windows tray menu's Pause and Auto-Enter items work (they did nothing), the menu is flat, and Auto-Enter is a checkbox that is never greyed out. ([#152](https://github.com/LivioGama/always/pull/152))
- **live typing:** a word is typed once it has held for 600 ms, and typed text is no longer deleted and retyped over punctuation or capitalisation, which made corrections constant. ([#156](https://github.com/LivioGama/always/pull/156))
- **auto-enter:** with live typing on, Return now waits 200 ms after the last typed key instead of 50 ms, so Codex and Claude Code send the prompt instead of adding a new line. ([#158](https://github.com/LivioGama/always/pull/158))
- **overlay:** with "Show live transcript" off, no live text appears any more; streaming local models and long sentences still showed it. ([#158](https://github.com/LivioGama/always/pull/158))
- **models:** a model download picked during setup survives a daemon restart and resumes where it stopped, and requesting the same download twice no longer runs two downloads into the same file. ([#158](https://github.com/LivioGama/always/pull/158))

## [0.1.1] - 2026-10-20

### Added
- **windows/linux:** a usable desktop app on Windows and Linux with the same onboarding journey as macOS. Windows uses named-pipe IPC; Linux packages declare their X11, ALSA and C++ runtime dependencies. Development and production are isolated — a dev daemon starts in standby beside production and takes the microphone through an acknowledged pause lease, so exiting dev never undoes a later manual pause in production. ([#138](https://github.com/LivioGama/always/pull/138))

### Fixed
- **windows:** `always start`, `always status` and `always stop` now work on Windows. They previously shelled out to Unix tools (`ps`, `kill`, `flock`) that don't exist there, reporting "not running" while the daemon was alive. The daemon now spawns detached and survives its terminal. ([#137](https://github.com/LivioGama/always/pull/137))
- **chunker:** a lost chunk no longer pastes the literal marker text `[audio saved: chunk N]` into the target app. Failed chunks are retried first; if the retry also fails, the committed chunks are pasted without the marker. ([#129](https://github.com/LivioGama/always/pull/129))
- **capture:** Always no longer cuts, crackles or ducks the music and calls playing on your Mac. Echo cancellation is now opt-in (`always config set capture_aec true`); without it, dictating over a video playing from the speakers relies on the speaker gate.
- **pause:** the idle pill's Play button and the per-app shortcut now resume listening instead of pausing everywhere, idle no longer stacks on top of another pause, and a reconnecting GUI shows an active mic-conflict or audio-output pause.
- **history:** Settings → History is no longer empty on a normal install. It read pasted text out of the diagnostic log, which never holds transcript text outside dev builds; the daemon now keeps a local history file (`~/Library/Application Support/always/history.jsonl`) that the tab reads, and **Delete All** clears it.
- **status overlay:** switching Settings → Status Overlay between Normal, Compact and Hidden now changes the indicator already on screen instead of waiting for the next one, and the setting says where the indicator appears.
- **onboarding:** the last setup page now offers the apps you are likely to dictate into (Slack, Messages, ChatGPT, Claude, Cursor, browsers, Mail, Notes…), running or installed, instead of the first eight running apps A→Z that left Slack off; password managers are never offered.
- **dictation:** accented words (déjà, ça, réponse…) are no longer dropped as a "mixed-script word" on the Groq engine, and Groq is told your language instead of always English.
- **models:** a model switch that fails to load now shows the error on its row instead of leaving "Loading…" spinning forever, and loading a model no longer freezes dictation.

## [0.1.0] - 2026-10-15

The first public release, installable on macOS, Linux and Windows with one command. It also ships everything listed under 0.0.2 below, which was never published on its own.

### Added
- **updates:** one updater for macOS, Linux and Windows replaces Sparkle. Always checks GitHub Releases at start and once a day and tells you when a newer version exists; it never installs by itself. `always update` (or the macOS **Install update** button) downloads the release and verifies every file, including the installer, against a minisign key built into the app before installing; `always update --check` only reports. Turn the check off with `always config set update_check false` or `ALWAYS_UPDATE_CHECK=0`. ([#122](https://github.com/LivioGama/always/pull/122))
- **install:** one command installs Always: `curl -fsSL https://raw.githubusercontent.com/LivioGama/always/main/scripts/install-always.sh | bash` on macOS and Linux, `irm https://raw.githubusercontent.com/LivioGama/always/main/scripts/install.ps1 | iex` on Windows. It picks the build for your platform and verifies its SHA-256 before installing. ([#108](https://github.com/LivioGama/always/pull/108))
- **release:** every release now ships macOS arm64, Linux x86_64 and aarch64 (tar.gz, deb, rpm) and Windows x86_64 builds, each with a `.sha256` checksum and a build provenance attestation you can check with `gh attestation verify`. ([#108](https://github.com/LivioGama/always/pull/108))
- **vocabulary:** on its first launch on macOS, Always imports your installed app names, your macOS Text Replacements and the dictionaries you built in Wispr Flow and SuperWhisper into its own, so it spells your words right from day one. ([#113](https://github.com/LivioGama/always/pull/113))

### Changed
- **website:** a redesigned landing page with a live dictation demo, a to-scale timeline of one sentence, and the install command for your operating system. ([#108](https://github.com/LivioGama/always/pull/108))

### Removed
- **install:** the DMG download and Homebrew cask instructions are gone; install with the one-line installer or the release archives. The macOS app is ad-hoc signed and not notarized, and the installer-delivered app opens without a quarantine prompt. ([#108](https://github.com/LivioGama/always/pull/108))

### Fixed
- **audio:** a capture helper that dies on startup is now always detected, so Always falls back to the plain recorder instead of sometimes listening to nothing. ([#108](https://github.com/LivioGama/always/pull/108))
- **my voice:** first-time voice enrollment now shows "Preparing voice model…" until recording has really started, and the speaker model downloads in the background at startup, so you no longer speak into a silent wait that ends in "not enough speech captured". ([#108](https://github.com/LivioGama/always/pull/108))
- **clipboard:** curly quotes, dashes, accents and other non-ASCII text are no longer pasted as mojibake ("it‚Äôs") when the daemon runs without a UTF-8 locale. ([#108](https://github.com/LivioGama/always/pull/108))
- **windows:** the daemon builds on Windows again, clipboard read and write work there, and the administrator check reports correctly. ([#108](https://github.com/LivioGama/always/pull/108))

## [0.0.2] - 2026-10-15

### Fixed
- **No dictated words lost** — at chunk seams (quiet-point cuts + 0.6 s seam context, duplicate words merged), in a quiet last sentence, to the grammar pass, or when the last chunk's STT pass fails (committed chunks are still pasted; the tail audio is saved and recovered by the Parakeet preview when available).
- **My Voice speaker gate never destroys the user** — early drop needs ~1 s of continuously non-matching audio; an unavailable embedder fails open; phone/reel speech around the user's words is trimmed before STT.
- **Master mute** fires once per Fn press (rdev no longer double-delivers it).
- **Recorder** is no longer recycled every ~100 s while media plays (24 h hygiene cap instead).
- Boot with Groq selected and no key falls back to on-device Apple STT instead of blocking every utterance.

### Added
- Live streaming Apple STT (strictly on-device): partials while speaking, near-instant final.
- Echo-cancelling capture helper (`always-capture`, VPIO) with `rec` fallback; engaged only while other audio plays.
- Instant live preview (Apple + Parakeet), deterministic "Always Fast" postprocess mode, voice-edit commands on the last paste ("scratch that", "change X to Y").
- Onboarding: setup mode for voice testing, HUD suppressed during setup, voiceprint enables the gate on completion.


### Added
- **Tauri v2 migration** — Application now uses Tauri v2 runtime: a single-process architecture with a Rust backend and a web frontend (React + Vite + Tailwind) in a native WebView container. Eliminates UDS daemon, orphan watchdog, and cross-process IPC.
- **Marketing website** (`web/`) — Professional landing page with Hero, Features (7-card grid), How It Works (3-step), Download (platform selector), Screenshots placeholders, and Footer. Built with React 19, Vite 7, Tailwind CSS 4, TypeScript 5.8.
- **Platform-specific install instructions** — README.md updated with installation commands for macOS (Homebrew tap + DMG), Linux (DEB/RPM), and Windows (MSI). Includes post-install permission steps for each platform.
- **Keyboard shortcuts table** — All six shortcuts documented in README.md with Linux (Super/Ctrl+Alt) and Windows (Win/Ctrl+Alt) modifier translations.
- **System requirements** — Documented minimum specs (4 GB RAM, 80 MB disk, platform version requirements) in README.md and the Download section.
- **docs/SETUP.md** — Comprehensive platform-specific setup guide covering:
  - **macOS:** DMG installation, Homebrew tap, microphone/input monitoring/accessibility permissions, quarantine override
  - **Linux:** DEB/RPM install, systemd service (`also-daemon`), udev rules for audio device access, ALSA/PipeWire/PulseAudio config
  - **Windows:** MSI install with admin privileges, Windows 10/11 microphone privacy settings
  - **Common:** API key configuration, local model download, log file locations, verbose logging
- **Updated docs/ARCHITECTURE.md** — Complete rewrite documenting Tauri v2 architecture:
  - Single-process design (Rust backend + WebView frontend)
  - Component diagram with cpal, Silero VAD, STT dispatch, AI filter, rdev
  - Full data flow: microphone → cpal → VAD → Groq/local STT → filter → paste/overlay
  - Frontend structure (web/ with Vite + React + Tailwind)
  - Security model (keychain storage, local-only voiceprint, TLS-only network, zero telemetry)
  - Cross-platform abstraction matrix (audio, paste, hotkeys, overlay, keychain)
  - Build & distribution commands and output formats
  - Tauri v2 Pages roadmap for full app migration
- **Data flow documentation** — Complete dictation pipeline documented with component diagram in ARCHITECTURE.md.

### Changed
- README.md rewritten with cross-platform focus: install instructions, shortcuts table, features list, documentation links, and system requirements added.
- Architecture documentation migrated from Swift-daemon + UDS model to Tauri v2 single-process model.
- CI output updated to document Tauri build targets (macOS dmg, Linux deb/rpm, Windows msi).

### Fixed
- Cross-platform permission documentation ensures users know exactly what to grant on each platform — previously only macOS permissions were well-documented.

## [0.0.1] - 2026-06-06

First tagged build. No prior public releases.
