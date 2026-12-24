import AppKit
import Foundation
import Combine
import os.log

class StateMonitor: ObservableObject {
    static let shared = StateMonitor()

    @Published var isPaused: Bool = false
    /// User-explicit global pause (the master kill switch). True iff the
    /// last Pause event arrived from a manual toggle, idle auto-pause,
    /// audio output auto-pause, or mic conflict — distinguishable from
    /// an `isPaused` that's just the per-app default for an unlisted
    /// bundle. The UI uses this to label the global toggle ("Resume
    /// globally" vs "Pause globally") and to choose whether the "for
    /// this app" allowlist control makes sense.
    @Published var isMasterPaused: Bool = false
    /// True when the idle watchdog paused listening (distinct from master).
    @Published var isIdleAutoPaused: Bool = false
    @Published var isAutoEnter: Bool = false
    @Published var isTranscribing: Bool = false
    @Published var isVoiceActivity: Bool = false
    /// Sticky between the daemon's `listeningStarted` and `listeningStopped`
    /// (or disconnect). Tracks daemon state only; the HUD is activity-only
    /// and should appear for voice activity or transcription, not idle waiting.
    @Published var isListeningActive: Bool = false
    /// Most recent speculative (streaming) transcript preview. Set when
    /// a TranscriptChunk arrives; cleared when a new utterance starts.
    @Published var partialTranscript: String = ""
    /// `partialTranscript` came from `TranscriptionInterimPending`: heard
    /// before "My Voice" verified the speaker, so it renders DIMMED and the
    /// listening badge is not raised for it (decision 2026-10-14).
    @Published var partialUnverified: Bool = false
    /// The daemon's own word on pause (Paused/Resumed[Quietly] events).
    /// The overlay follows THIS, not the local `isPaused` prediction: the
    /// prediction depends on this process's focused-app view and its copy
    /// of the allowlist, and when either lagged it hid the HUD for the
    /// whole utterance while the daemon was transcribing (2026-10-14).
    @Published var daemonPaused: Bool = false
    /// Whether the current active model supports streaming transcription.
    /// Cached from ModelManagerClient to avoid actor isolation issues.
    @Published var currentModelSupportsStreaming: Bool = false
    /// Connection state to daemon. UI can show "Reconnecting…" if degraded.
    @Published var isDaemonConnected: Bool = false
    @Published var isDaemonDegraded: Bool = false
    /// The daemon reported its mic recorder stuck (`MicUnavailable`); drives
    /// the menu bar's "Mic stuck — Fix" row. Cleared when audio resumes.
    @Published var isMicUnavailable: Bool = false
    /// Bundle ids whose per-app override sets `paused: false` — i.e.
    /// the user's resumed-app allowlist. Pulled from
    /// `per_app_settings_json` and refreshed whenever the daemon
    /// acknowledges a `SetAppPaused` write.
    @Published var resumedBundleIds: Set<String> = []
    /// Human-readable reason a watchdog paused listening ("Zoom is
    /// using the mic", "audio playing"), nil when no watchdog pause is
    /// active. Drives explanatory copy in the menu/overlay.
    @Published var pauseReason: String? = nil
    /// Watchdog pause sources the daemon reported active ("mic_conflict",
    /// "audio_output"). Part of the local pause prediction: leaving them
    /// out made every focus change / master toggle predict "listening"
    /// while the daemon stayed paused, so the menu-bar icon drifted.
    @Published var autoPauseSources: Set<String> = []

    /// True while onboarding is visible. Toggles the daemon's setup mode,
    /// which bypasses per-app pause rules so the user can test voice
    /// typing during setup without having to add an app to the allowlist.
    @Published var isSetupMode: Bool = false

    private var cancellables = Set<AnyCancellable>()
    private var udsClient: UDSClient
    private let cliService = CLIService()
    private let logger = Logger(subsystem: "com.always.app", category: "state-monitor")
    private var respawnInFlight = false
    private var isBootstrapping = false
    /// True for ~300ms after receiving a `Hello` event — suppresses
    /// overlay flashes for initial-state events that the daemon sends
    /// immediately after every (re)connection (AutoEnterEnabled, etc.).
    private var isInitialSync = false

    /// Stale-overlay watchdog leases. The daemon re-emits
    /// `VoiceActivityDetected` every ~2s while an utterance is live and
    /// guarantees a terminal event on every exit path — but a UDS
    /// reconnect can still swallow the terminal frame. Each lease clears
    /// its flag if no fresh event arrives within the window, so a lost
    /// terminal event strands the overlay for at most one lease, never
    /// forever.
    private var voiceLeaseWork: DispatchWorkItem?
    private var transcribingLeaseWork: DispatchWorkItem?
    /// When the current transcription started. Drives the elapsed-time
    /// overlay ("Transcribing… 12s") that replaces the bare badge once a
    /// wait runs long enough to read as a hang.
    private var transcribingSince: Date?
    private var transcribingTicker: Timer?
    /// Show elapsed seconds only after this long — short transcriptions
    /// keep the clean badge.
    private let transcribingElapsedThreshold: TimeInterval = 5.0
    /// 3× the daemon heartbeat cadence — tolerates two dropped beats.
    private let voiceLeaseSeconds: TimeInterval = 6.0
    /// An unverified preview with no update for this long is stale (the
    /// daemon dropped the utterance and said so, or the event was lost).
    private let unverifiedLeaseSeconds: TimeInterval = 2.5
    private var unverifiedLeaseWork: DispatchWorkItem?
    /// The daemon re-emits TranscribingStarted every ~2s while a
    /// transcription is genuinely in flight (speculation waits and the
    /// blocking fallback both heartbeat), so 4 missed beats means the
    /// daemon-side work is gone — clear the badge.
    private let transcribingLeaseSeconds: TimeInterval = 8.0

    /// Diagnostic logger — goes only to `os.Logger`. The previous
    /// implementation also wrote `/tmp/statemonitor.log`; that file
    /// is now gone, see UDSClient's `log()` comment for rationale.
    private func log(_ message: String) {
        logger.debug("\(message, privacy: .public)")
    }

    private init() {
        self.udsClient = UDSClient(connectOnInit: false)
        setupUDSEventListener()
        setupOverlaySubscription()
        setupConnectionMonitoring()
        setupFocusedAppPauseSync()
        logger.info("Initialized with UDSClient and overlay subscription")

        // Wire daemon respawn: if UDSClient gives up reconnecting, the daemon
        // process is dead — start a fresh one. Debounced so multiple watchdog
        // signals don't pile up subprocesses.
        udsClient.onDaemonNeedsRespawn = { [weak self] in
            self?.respawnDaemonIfNeeded()
        }
    }

    /// Mirror UDSClient connection state into @Published props for the UI.
    private func setupConnectionMonitoring() {
        udsClient.$isConnected
            .receive(on: DispatchQueue.main)
            .sink { [weak self] connected in
                if self?.isDaemonConnected != connected { self?.isDaemonConnected = connected }
                if !connected {
                    // Daemon went away — drop sticky listening state so the
                    // overlay actually disappears instead of lingering.
                    self?.isListeningActive = false
                    self?.isVoiceActivity = false
                    self?.isTranscribing = false
                    // The restarted daemon re-reports it in its initial burst.
                    self?.isMicUnavailable = false
                }
                if connected {
                    self?.endBootstrap()
                    // Daemon restart clears in-memory focus + pause state.
                    // Re-push what the GUI already knows so listening resumes
                    // without requiring an app switch.
                    FocusedAppMonitor.shared.resyncCurrentAppToDaemon()
                    // Audio state is pushed on property changes, so a fresh
                    // daemon (restart, or the very first connect racing the
                    // listener install) never learns the CURRENT playback
                    // state until it next toggles — which may be never if
                    // media was already playing. Re-push it, but staggered
                    // past the focus resync above and the .hello 0.3s
                    // isInitialSync window so it can't race either into a
                    // spurious master-pause.
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.35) {
                        AudioOutputMonitor.shared.resyncToDaemon()
                    }
                    // A (re)connect often follows a daemon restart — the moment
                    // TCC grants may have changed (fresh install, bundle bump).
                    PermissionsManager.shared.refresh()
                }
            }
            .store(in: &cancellables)
        udsClient.$isDegraded
            .receive(on: DispatchQueue.main)
            .sink { [weak self] degraded in
                self?.isDaemonDegraded = degraded
            }
            .store(in: &cancellables)
    }

    /// Once the daemon's updater reports `UpdateProgress{installing}`, the
    /// verified installer quits the daemon and the app on purpose and relaunches
    /// the new bundle. The daemon vanishing is then expected, so the watchdog
    /// must not race the installer by respawning a daemon from the old bundle.
    /// Time-boxed so a failed installer never leaves the app daemon-less.
    private var respawnSuppressedUntil: Date?

    func suppressDaemonRespawn(for seconds: TimeInterval) {
        respawnSuppressedUntil = Date().addingTimeInterval(seconds)
    }

    /// End the suppression early or on timeout. If the daemon is gone,
    /// bring it back now — the UDS respawn request is a one-shot latch per
    /// outage and was already consumed while suppressed.
    func resumeDaemonRespawn() {
        respawnSuppressedUntil = nil
        if !isDaemonConnected { respawnDaemonIfNeeded() }
    }

    /// Force-restart daemon. Kills any stale process first, then starts
    /// fresh. This is the nuclear option — used when the watchdog has
    /// given up on reconnecting, meaning the old daemon is truly broken.
    private func respawnDaemonIfNeeded() {
        guard !respawnInFlight, !isBootstrapping else { return }
        if let until = respawnSuppressedUntil, until > Date() {
            logger.info("Daemon respawn suppressed — the updater's installer is restarting the app")
            return
        }
        respawnInFlight = true
        logger.warning("Force-restarting daemon (stale process suspected)")
        Task { [weak self] in
            defer { self?.respawnInFlight = false }
            do {
                _ = try await self?.cliService.restartDaemon()
                self?.logger.info("Daemon force-restart completed")
            } catch {
                self?.logger.error("Daemon force-restart failed: \(error.localizedDescription)")
            }
        }
    }
    
    /// "Mic stuck — Fix": restart the daemon. `restartDaemon` kills the stale
    /// daemon and reaps the audio children (`always-capture`, `rec`) it left
    /// holding the mic, then starts a fresh one.
    func fixStuckMic() {
        guard !respawnInFlight else { return }
        respawnInFlight = true
        logger.warning("Mic stuck — restarting daemon and reaping audio children")
        Task { [weak self] in
            defer { self?.respawnInFlight = false }
            do {
                _ = try await self?.cliService.restartDaemon()
            } catch {
                self?.logger.error("Mic fix restart failed: \(error.localizedDescription)")
            }
        }
    }

    /// Connect as soon as the UDS socket is listening (retries until live).
    func connectToDaemon() {
        udsClient.connect()
    }

    func beginBootstrap() {
        isBootstrapping = true
        udsClient.setBootstrapping(true)
    }

    func endBootstrap() {
        guard isBootstrapping else { return }
        isBootstrapping = false
        udsClient.setBootstrapping(false)
    }

    /// Stop UDS reconnect/respawn while the GUI is exiting.
    func prepareForQuit() {
        udsClient.shutdownForHostQuit()
        cancellables.removeAll()
    }

    deinit {
        // `removeAll` cancels and drops every subscription atomically.
        // Using `forEach { $0.cancel() }` left the array populated, so a
        // late publisher emit could still reach a stale sink during
        // teardown.
        cancellables.removeAll()
    }

    /// Tell the daemon (in-process) to toggle pause. The daemon mutates its
    /// own state and broadcasts the resulting Paused/Resumed event back to
    /// every subscriber, including us. Going through the daemon — instead
    /// of spawning a CLI subprocess — is what makes the overlay update.
    ///
    /// Updates @Published state and flashes the overlay optimistically so
    /// the UI feels instant. The daemon's echo arrives milliseconds later
    /// and the changed-guard in handleDaemonEvent suppresses the duplicate.
    /// Toggle the **master** pause flag (not per-app allowlist). The daemon
    /// recomputes effective pause; we predict locally so the UI matches.
    func togglePause() {
        // Mirrors the daemon (`pause_commands::toggle_global`): while
        // anything the user may override is pausing, the toggle resumes.
        if isMasterPaused || isIdleAutoPaused || !autoPauseSources.isEmpty {
            predictUserResume()
        } else {
            isMasterPaused = true
            isPaused = true
        }
        StatusOverlayController.shared.flash(state: isPaused ? .paused : .resumed)
        udsClient.sendCommand("TogglePause")
    }

    /// Explicit, idempotent resume (the idle pill's Play button). Never
    /// pauses — the pill used to run `toggle-pause`, which turned an idle
    /// or mic-conflict pause into "paused everywhere".
    func resumeListening() {
        predictUserResume()
        StatusOverlayController.shared.hideIdleResumeWidget()
        StatusOverlayController.shared.flash(state: isPaused ? .paused : .resumed)
        udsClient.sendCommand("Resume")
    }

    private func predictUserResume() {
        isMasterPaused = false
        isIdleAutoPaused = false
        autoPauseSources.removeAll()
        pauseReason = nil
        applyLocalEffectivePauseState()
    }

    /// Toggle daemon setup mode: when enabled, bypasses per-app pause rules
    /// so recording and pasting work during onboarding even when the focused
    /// app is Always itself. Used by OnboardingView on appear/disappear.
    func setSetupMode(enabled: Bool) {
        isSetupMode = enabled
        udsClient.sendSetupMode(enabled: enabled)
        if enabled {
            // The setup window is the only UI: kill any toast that was
            // mid-animation and suppress all future HUD surfaces.
            StatusOverlayController.shared.hideAllForSetup()
            logger.info("setup mode enabled — per-app pause bypassed, HUD suppressed")
        } else {
            logger.info("setup mode disabled — per-app pause restored")
        }
    }

    /// Predict `isPaused` from master + idle + focused-app allowlist.
    /// Daemon events remain authoritative; this covers optimistic UI.
    /// Recompute the effective pause flag.
    ///
    /// Called from four sites, one of which is every focused-app change —
    /// 326 of those in a four-hour sample. Combine republishes on every
    /// assignment whether the value changed or not, and each republish
    /// re-ran the overlay decision, so this was a major amplifier of the
    /// show/hide churn. Assign only on a real change.
    func applyLocalEffectivePauseState() {
        let desired: Bool
        if isMasterPaused || isIdleAutoPaused || !autoPauseSources.isEmpty {
            desired = true
        } else if let bundle = FocusedAppMonitor.shared.currentBundleId {
            desired = !resumedBundleIds.contains(bundle)
        } else {
            desired = true
        }
        if isPaused != desired {
            isPaused = desired
        }
    }

    private func setupFocusedAppPauseSync() {
        FocusedAppMonitor.shared.$currentBundleId
            .receive(on: DispatchQueue.main)
            .sink { [weak self] _ in
                self?.applyLocalEffectivePauseState()
            }
            .store(in: &cancellables)
    }

    /// Set auto-enter to an explicit value and persist to DB.
    func setAutoEnter(_ enabled: Bool) {
        guard enabled != isAutoEnter else { return }
        isAutoEnter = enabled
        StatusOverlayController.shared.flash(state: enabled ? .autoEnterOn : .autoEnterOff)
        struct Payload: Encodable { let enabled: Bool }
        udsClient.sendCommandWithData("SetAutoEnter", Payload(enabled: enabled))
        Task { [cliService] in
            _ = try? await cliService.setConfig(
                key: "stt_auto_enter",
                value: enabled ? "true" : "false"
            )
        }
    }

    /// Same as setAutoEnter, toggling from current state (menu shortcuts).
    func toggleAutoEnter() {
        setAutoEnter(!isAutoEnter)
    }

    /// Set the transcription language live. `nil` (or `"auto"`) reverts to
    /// auto-detect. Only engines that declare `supports_language_selection`
    /// (currently NVIDIA Nemotron 3.5 ASR Streaming) bake a fixed code into
    /// their decode — other engines ignore it and keep auto-detecting.
    ///
    /// Unlike `applyRuntimePreferences`, this hits its own dedicated
    /// `SetLanguage` UDS command: the daemon writes `cfg.lang`, persists it
    /// to the prefs DB, and rebuilds the active transcriber itself, so no
    /// separate CLI `setConfig` call is needed here.
    func setLanguage(_ lang: String?) {
        struct Payload: Encodable { let lang: String }
        udsClient.sendCommandWithData("SetLanguage", Payload(lang: lang ?? "auto"))
    }

    /// Push sensitivity + auto-enter delay to the running daemon after
    /// Settings writes them to the DB.
    func applyRuntimePreferences(from config: Config) {
        guard isDaemonConnected else { return }
        struct Payload: Encodable {
            let auto_enter_delay_ms: UInt32
            let energy_threshold: Double
            let silence_secs: Double
            let cooldown_ms: UInt32
            let silero_threshold: Float
            let adaptive_silence: Bool
            let audible_status_sound: String
            let stt_live_preview: Bool
            let live_typing: Bool
        }
        let payload = Payload(
            auto_enter_delay_ms: UInt32(max(0, config.autoEnterDelayMs)),
            energy_threshold: config.sttEnergyThreshold,
            silence_secs: config.sttSilence,
            cooldown_ms: UInt32(max(0, config.sttCooldownMs)),
            silero_threshold: config.sileroThreshold,
            adaptive_silence: config.sttAdaptiveSilence,
            audible_status_sound: config.audibleStatusSound,
            stt_live_preview: config.sttLivePreview,
            live_typing: config.liveTyping ?? false
        )
        udsClient.sendCommandWithData("ApplyRuntimePreferences", payload)
    }

    /// Send a parameterless command to the daemon.
    /// Exposed so other services don't need their own UDSClient instance —
    /// only one connection should exist per app process.
    func sendCommand(_ name: String) {
        udsClient.sendCommand(name)
    }

    /// Send a JSON-tagged command with a typed payload. Used for
    /// approve/reject correction flows that carry a UUID.
    func sendCommandWithData<T: Encodable>(_ name: String, _ payload: T) {
        udsClient.sendCommandWithData(name, payload)
    }

    /// Write a `paused` override for the given bundle id. `nil` clears
    /// the override (the app reverts to the default-paused fallback).
    ///
    /// This is how the per-app allowlist is edited from the UI:
    /// "Resume for this app" sends `paused: false`, "Pause for this app"
    /// sends `paused: true` (force-pause this specific app even if the
    /// default were ever flipped), and "Remove from allowlist" sends
    /// `paused: nil`.
    func setAppPaused(bundleId: String, paused: Bool?) {
        struct Payload: Encodable {
            let bundle_id: String
            let paused: Bool?
        }
        if paused == false {
            resumedBundleIds.insert(bundleId)
        } else {
            resumedBundleIds.remove(bundleId)
        }
        if bundleId == FocusedAppMonitor.shared.currentBundleId {
            applyLocalEffectivePauseState()
        }
        udsClient.sendCommandWithData(
            "SetAppPaused",
            Payload(bundle_id: bundleId, paused: paused)
        )
    }
    
    /// Recompute the overlay whenever any state that contributes to it
    /// changes. Pause states (per-app, master, idle) suppress everything
    /// so switching focus to a paused app immediately hides the listening
    /// / transcribing HUD — the user's signal that we stopped listening.
    private func setupOverlaySubscription() {
        let inputs: [AnyPublisher<Void, Never>] = [
            $isTranscribing.map { _ in () }.eraseToAnyPublisher(),
            $isVoiceActivity.map { _ in () }.eraseToAnyPublisher(),
            $isListeningActive.map { _ in () }.eraseToAnyPublisher(),
            $isPaused.map { _ in () }.eraseToAnyPublisher(),
            $daemonPaused.map { _ in () }.eraseToAnyPublisher(),
            $isMasterPaused.map { _ in () }.eraseToAnyPublisher(),
            $isIdleAutoPaused.map { _ in () }.eraseToAnyPublisher(),
            $isDaemonConnected.map { _ in () }.eraseToAnyPublisher(),
            $partialTranscript.map { _ in () }.eraseToAnyPublisher(),
            $partialUnverified.map { _ in () }.eraseToAnyPublisher(),
        ]
        Publishers.MergeMany(inputs)
            .sink { [weak self] _ in
                // `@Published` emits in `willSet`: when this closure runs,
                // the property being assigned still holds its OLD value.
                // Rendering synchronously here read stale state — preview
                // text showed one update late, and a hide could be skipped
                // until some later write happened to re-render. Render on
                // the next main-queue turn instead, once every write the
                // current handler makes has landed; a burst of writes (the
                // three clears on TranscriptFinal) collapses into one
                // render. Handlers on the latency-critical path also call
                // `updateOverlay()` directly after their writes.
                DispatchQueue.main.async { [weak self] in
                    self?.updateOverlay()
                }
            }
            .store(in: &cancellables)

        // Subscribe to ModelManagerClient to track streaming support
        Task { @MainActor [weak self] in
            guard let self = self else { return }
            ModelManagerClient.shared.$models
                .receive(on: DispatchQueue.main)
                .sink { [weak self] _ in self?.updateStreamingSupport() }
                .store(in: &self.cancellables)
            ModelManagerClient.shared.$activeBackend
                .receive(on: DispatchQueue.main)
                .sink { [weak self] _ in self?.updateStreamingSupport() }
                .store(in: &self.cancellables)
            // Initial update
            self.updateStreamingSupport()
        }
    }

    /// Update the cached streaming support flag from ModelManagerClient.
    @MainActor
    private func updateStreamingSupport() {
        currentModelSupportsStreaming = ModelManagerClient.shared.activeModelSupportsStreaming
    }

    /// What the overlay SHOULD be showing right now. `nil` means hidden.
    ///
    /// Pure: reads state, calls nothing. Separated from applying it so the
    /// decision can be compared against what is already on screen.
    private func desiredOverlayState() -> OverlayState? {
        // Connection lost or any pause-class state active → hidden.
        if !isDaemonConnected || isMasterPaused || daemonPaused || isIdleAutoPaused {
            if isVoiceActivity || isTranscribing || !partialTranscript.isEmpty {
                logger.info("overlay_suppressed connected=\(self.isDaemonConnected, privacy: .public) master=\(self.isMasterPaused, privacy: .public) daemonPaused=\(self.daemonPaused, privacy: .public) idle=\(self.isIdleAutoPaused, privacy: .public)")
            }
            return nil
        }
        // Activity-only model: the overlay represents something happening
        // (you speaking or the daemon transcribing), not "daemon is alive".
        //
        // Partial text renders whenever the daemon sent some — during the
        // transcribing wait AND while the user is still talking
        // (voiceActivity). The daemon is the authority on when previews
        // flow (streaming engine, consume mode, the stt_live_preview
        // pref, or the free speculative pass at a pause), so the old
        // `currentModelSupportsStreaming` render gate is gone: it
        // silently discarded previews the daemon deliberately produced
        // on the cloud backend.
        // Preview heard before speaker verification: shown at once, dimmed.
        if partialUnverified && !partialTranscript.isEmpty && !isTranscribing {
            return .unverifiedPreview(text: partialTranscript)
        }
        if isTranscribing {
            if !partialTranscript.isEmpty {
                return .transcribingWithText(text: partialTranscript, isInterim: true)
            }
            let elapsed = transcribingSince.map { Date().timeIntervalSince($0) } ?? 0
            return elapsed >= transcribingElapsedThreshold
                ? .transcribingElapsed(seconds: Int(elapsed))
                : .transcribing
        }
        if isVoiceActivity {
            if !partialTranscript.isEmpty {
                return .transcribingWithText(text: partialTranscript, isInterim: true)
            }
            return .voiceActivity
        }
        return nil
    }

    /// Last state actually pushed to the overlay. Outer `nil` = nothing
    /// applied yet (or the window was taken over by a flash), inner `nil`
    /// = deliberately hidden.
    private var appliedOverlay: OverlayState??

    /// The overlay is taken away from this state machine while a flash
    /// owns the window. Call this when the flash ends so the next real
    /// state change is not swallowed as "already applied".
    func invalidateAppliedOverlay() {
        appliedOverlay = nil
    }

    /// A flash is handing the window back. If the user is still speaking or
    /// a transcription is running, re-show that live state at once and
    /// return true; otherwise forget what was applied (the flash replaced
    /// it) and return false so the caller hides the window. Never hides
    /// anything itself — the idle resume widget must survive a flash end.
    func reapplyLiveOverlay() -> Bool {
        appliedOverlay = nil
        guard let desired = desiredOverlayState() else { return false }
        appliedOverlay = .some(desired)
        StatusOverlayController.shared.show(state: desired)
        return true
    }

    /// Render the desired state, but only when it actually changed.
    ///
    /// This used to re-apply on EVERY emission of the eight publishers it
    /// observes, calling `show()`/`hide()` blindly. Measured over four
    /// hours of real use: 2.0 `show()` calls per daemon event, a median of
    /// 4 and a maximum of 35 shows within a single appearance, and 481
    /// hide requests of which 67 had no daemon event behind them at all
    /// and 76 landed within 300 ms of the daemon saying "show". Each
    /// redundant `show()` restarted the minimum-visible clock and each
    /// redundant `hide()` started another fade, which is what made the
    /// badge feel like it arrived late and left slowly. 12.5% of
    /// `VoiceActivityDetected` events produced no visible badge at all.
    ///
    /// Comparing against what is already applied costs one `Equatable`
    /// check — `OverlayState` already conforms — and removes the entire
    /// class of problem at its source.
    private func updateOverlay() {
        // The dots follow the live voice only in the "Listening" phase —
        // the user is speaking and nothing is being transcribed yet. From
        // the speculative kickoff on they return to the steady wave, which
        // means "working". Idempotent, so it sits ahead of the dedupe guard:
        // the phase can change without the rendered state changing (live
        // preview text is the same state in both phases).
        StatusOverlayController.shared.setVoiceDriven(isVoiceActivity && !isTranscribing)
        let desired = desiredOverlayState()
        guard appliedOverlay != .some(desired) else { return }
        appliedOverlay = .some(desired)
        if desired != nil && isPaused {
            logger.info("overlay_shown_local_prediction_was_paused bundle=\(FocusedAppMonitor.shared.currentBundleId ?? "nil", privacy: .public) resumed=\(self.resumedBundleIds.count, privacy: .public)")
        }
        if let desired {
            StatusOverlayController.shared.show(state: desired)
        } else {
            StatusOverlayController.shared.hide()
        }
    }

    /// Start the 1s ticker that re-renders the transcribing overlay with
    /// elapsed time. Idempotent; stopped by `stopTranscribingTicker`.
    private func startTranscribingTicker() {
        if transcribingSince == nil {
            transcribingSince = Date()
        }
        guard transcribingTicker == nil else { return }
        DispatchQueue.main.async { [weak self] in
            guard let self, self.transcribingTicker == nil else { return }
            self.transcribingTicker = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) {
                [weak self] _ in
                guard let self, self.isTranscribing else { return }
                self.updateOverlay()
            }
        }
    }

    private func stopTranscribingTicker() {
        transcribingSince = nil
        DispatchQueue.main.async { [weak self] in
            self?.transcribingTicker?.invalidate()
            self?.transcribingTicker = nil
        }
    }

    private func showOngoingOverlayIfNeeded() {
        updateOverlay()
    }

    /// (Re)arm the voice-activity lease. Called on every
    /// `voiceActivityDetected` — the daemon's 2s heartbeat keeps pushing
    /// the expiry forward while the utterance is genuinely live.
    private func armVoiceLease() {
        voiceLeaseWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.isVoiceActivity else { return }
            self.log("voiceActivity lease expired — clearing stale overlay")
            self.isVoiceActivity = false
        }
        voiceLeaseWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + voiceLeaseSeconds, execute: work)
    }

    /// Unverified previews carry no lifecycle events of their own (no
    /// VoiceActivityDetected until verification), so they expire unless
    /// refreshed.
    private func armUnverifiedLease() {
        unverifiedLeaseWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.partialUnverified else { return }
            self.partialUnverified = false
            if !self.isVoiceActivity && !self.isTranscribing { self.partialTranscript = "" }
        }
        unverifiedLeaseWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + unverifiedLeaseSeconds, execute: work)
    }

    private func cancelVoiceLease() {
        voiceLeaseWork?.cancel()
        voiceLeaseWork = nil
    }

    private func armTranscribingLease() {
        transcribingLeaseWork?.cancel()
        let work = DispatchWorkItem { [weak self] in
            guard let self, self.isTranscribing else { return }
            self.log("transcribing lease expired — clearing stale overlay")
            self.isTranscribing = false
        }
        transcribingLeaseWork = work
        DispatchQueue.main.asyncAfter(deadline: .now() + transcribingLeaseSeconds, execute: work)
    }

    private func cancelTranscribingLease() {
        transcribingLeaseWork?.cancel()
        transcribingLeaseWork = nil
    }

    private func setupUDSEventListener() {
        NotificationCenter.default.publisher(for: .daemonEvent)
            .compactMap { $0.object as? DaemonEvent }
            .sink { [weak self] event in
                self?.log("received daemon event: \(event.type.rawValue)")
                self?.handleDaemonEvent(event)
            }
            .store(in: &cancellables)
    }

    private func handleDaemonEvent(_ event: DaemonEvent) {
        switch event.type {
        case .hello:
            // Daemon sends a batch of current-state events immediately after Hello.
            // Suppress overlay flashes during this ~300ms window so reconnecting
            // doesn't pop "Auto-Enter On" / "Paused" badges at the user.
            isInitialSync = true
            // A (re)started daemon re-states its active sources in the
            // burst that follows; drop what the previous one reported.
            autoPauseSources.removeAll()
            DispatchQueue.main.asyncAfter(deadline: .now() + 0.3) { [weak self] in
                self?.isInitialSync = false
            }
        case .paused:
            daemonPaused = true
            let changed = !isPaused
            isPaused = true
            if changed {
                StatusOverlayController.shared.flash(state: .paused)
            }
        case .resumed:
            daemonPaused = false
            let changed = isPaused
            isPaused = false
            StatusOverlayController.shared.hideIdleResumeWidget()
            if changed {
                StatusOverlayController.shared.flash(state: .resumed)
            }
        case .pausedQuietly:
            // State-only update — no overlay flash. Origin: focus
            // change (mouse window switch, Mission Control) where
            // the user already knows what they did.
            isPaused = true
            daemonPaused = true
        case .resumedQuietly:
            isPaused = false
            daemonPaused = false
            StatusOverlayController.shared.hideIdleResumeWidget()
        case .autoEnterEnabled:
            let changed = !isAutoEnter
            isAutoEnter = true
            if changed && !isInitialSync {
                StatusOverlayController.shared.flash(state: .autoEnterOn)
            }
        case .autoEnterDisabled:
            let changed = isAutoEnter
            isAutoEnter = false
            if changed && !isInitialSync {
                StatusOverlayController.shared.flash(state: .autoEnterOff)
            }
        case .listeningStarted:
            isListeningActive = true
            showOngoingOverlayIfNeeded()
        case .listeningStopped:
            isListeningActive = false
            isVoiceActivity = false
            updateOverlay()
        case .transcribingStarted:
            // Re-emitted every ~2s as a keep-alive during long waits, so
            // only treat the first as the start of a new transcription.
            if !isTranscribing {
                isTranscribing = true
                partialTranscript = ""   // reset preview for new utterance
                startTranscribingTicker()
            }
            armTranscribingLease()
            updateOverlay()
        case .transcribingStopped:
            if isTranscribing { isTranscribing = false }
            cancelTranscribingLease()
            stopTranscribingTicker()
            updateOverlay()
        case .transcriptChunk, .transcriptionInterim:
            // Streaming and speculative previews share the same UTF-8 text
            // contract.  A valid preview proves the transcription is still
            // active, so it must also keep the HUD lease alive.
            if let text = event.data?["text"], !text.isEmpty {
                partialUnverified = false
                unverifiedLeaseWork?.cancel()
                partialTranscript = text
                armTranscribingLease()
                updateOverlay()
            }
        case .transcriptionInterimPending:
            if let text = event.data?["text"], !text.isEmpty {
                partialUnverified = true
                partialTranscript = text
                armUnverifiedLease()
            }
        case .voiceLevel, .transcriptRejected:
            break
        case .transcriptFinal:
            // The phrase is fully done. Force-clear the ongoing state
            // so the "Listening" overlay disappears immediately —
            // VoiceActivityEnded sometimes lags or is suppressed by
            // residual room noise.
            isTranscribing = false
            isVoiceActivity = false
            partialTranscript = ""
            partialUnverified = false
            cancelVoiceLease()
            cancelTranscribingLease()
            stopTranscribingTicker()
            // Hide now, from the fully-cleared state. Rendering from inside
            // the individual writes above re-showed "Listening" for one
            // step (transcribing cleared, voice not yet), which restarted
            // the minimum-visible clock and kept the HUD up ~1 s after the
            // paste.
            // The HUD leaves here and is not brought back: SPEC §5 "Leaves
            // as soon as the text is final". A 1.5 s re-show of the final
            // text used to follow on streaming models, on a timer that
            // could not be cancelled and bypassed `appliedOverlay` — it
            // kept the HUD up after the paste and could hide the badge of
            // the NEXT utterance if the user spoke again within it.
            updateOverlay()
        case .voiceActivityDetected:
            // Fresh utterance start (not a mid-utterance heartbeat):
            // drop any stale partial from the previous one so the badge
            // opens clean instead of flashing old words.
            // Exception: the dimmed unverified preview of THIS utterance —
            // VoiceActivityDetected is exactly the verification moment, and
            // the daemon re-sends the same text as verified right after.
            if !isVoiceActivity && !isTranscribing && !partialUnverified {
                partialTranscript = ""
            }
            isVoiceActivity = true
            armVoiceLease()
            showOngoingOverlayIfNeeded()
            logger.debug("VoiceActivityDetected -> overlay")
        case .voiceActivityEnded:
            if isVoiceActivity { isVoiceActivity = false }
            if partialUnverified {
                // Rejected / abandoned before verification: drop the dimmed text.
                partialUnverified = false
                partialTranscript = ""
                unverifiedLeaseWork?.cancel()
            }
            cancelVoiceLease()
            // Render now, after the writes, like the show path does —
            // otherwise the hide waits one more main-queue turn for the
            // publisher sink.
            updateOverlay()
            logger.debug("VoiceActivityEnded -> hide overlay")
        case .transcriptionFiltered:
            // Transcription was rejected — clear ongoing state and flash
            // a brief "Filtered" overlay so the user knows the daemon
            // heard them but suppressed the paste.
            isTranscribing = false
            isVoiceActivity = false
            partialTranscript = ""
            partialUnverified = false
            cancelVoiceLease()
            cancelTranscribingLease()
            let reason = event.data?["reason"] ?? ""
            StatusOverlayController.shared.flash(state: .filtered(reason: reason), duration: 1.8)
        case .transcriptionFailed:
            // STT/Groq error — clear ongoing state and flash a red error
            // overlay so the user isn't left on a stuck "Processing…".
            isTranscribing = false
            isVoiceActivity = false
            partialTranscript = ""
            cancelVoiceLease()
            cancelTranscribingLease()
            let message = event.data?["message"] ?? "Transcription failed"
            StatusOverlayController.shared.flash(
                state: .transcriptionFailed(message: message),
                duration: 3.0,
                forceVisible: true
            )
        case .sttFallbackEngaged:
            // Groq is unreachable — the daemon degraded to a local model.
            // One-shot notice per daemon run: dictation keeps working,
            // but the user should know quality/latency may differ until
            // the connection recovers.
            let model = event.data?["model"] ?? "local model"
            StatusOverlayController.shared.flash(state: .sttFallback(model: model), duration: 4.0)
        case .groqUsage:
            GroqUsageStore.shared.apply(event.groqUsage)
        case .groqQuotaExhausted:
            // Async: the modal must not block this event handler.
            Task { @MainActor in GroqQuotaPrompt.present() }
        case .lowMicrophoneVolume:
            // Microphone volume is too low - flash a warning overlay
            if let energy = event.data?["energy"] as? Double {
                StatusOverlayController.shared.flash(state: .lowMicrophoneVolume(energy: energy), duration: 3.0)
            }
        case .correctionLogged:
            // Per-pair confirmation (⌃⌥X applied a wrong→right
            // substitution to glossary.json). Flash the actual
            // pair text so the user sees what was learned, not
            // just that something happened.
            if let payload = event.correctionLogged {
                StatusOverlayController.shared.flash(
                    state: .correctionSaved(wrong: payload.wrong, right: payload.right),
                    duration: 2.5
                )
            }
        case .grammarCorrected:
            // Async LLM grammar patch replaced the pasted text — flash a
            // brief confirmation so the user knows their text was silently updated.
            StatusOverlayController.shared.flash(state: .grammarCorrected, duration: 1.5)
        case .micUnavailable:
            if let payload = event.micUnavailable, isMicUnavailable != payload.unavailable {
                logger.warning("daemon mic unavailable=\(payload.unavailable, privacy: .public)")
                isMicUnavailable = payload.unavailable
            }
        case .shortcutListenerStatus:
            // Ground truth from the daemon about its event tap. Routed into
            // PermissionsManager so the Settings banner can say "shortcuts
            // inactive" even when the GUI's own TCC check looks fine.
            if let payload = event.shortcutListenerStatus {
                PermissionsManager.shared.updateDaemonShortcutStatus(
                    granted: payload.input_monitoring_granted
                )
            }
        case .correctionCaptureResult:
            // Summary outcome of a ⌃⌥X press. The "applied" case
            // is already covered by per-pair `.correctionLogged`
            // overlays above; here we only surface the
            // negative outcomes so the user knows their press
            // registered but produced no change.
            let outcome = event.data?["outcome"] ?? ""
            let label: String
            switch outcome {
            case "applied":
                return  // already handled per-pair
            case "no_recent_paste":
                label = "No recent paste to compare"
            case "no_change":
                label = "Selection matches paste"
            case "no_correction_pairs":
                label = "No clear corrections found"
            case "error":
                label = "Capture failed"
            default:
                label = "Capture: \(outcome)"
            }
            StatusOverlayController.shared.flash(
                state: .correctionEmpty(reason: label),
                duration: 1.8
            )
        case .autoEnterCountdownStarted, .autoEnterCountdownTick:
            let ms = event.countdownStart?.remaining_ms ?? event.countdownTick?.remaining_ms ?? 0
            let seconds = max(0, Int((ms + 999) / 1000))
            // Persistent overlay: replaces flash. Stays visible
            // until Finished/Cancelled clears it.
            StatusOverlayController.shared.show(state: .autoEnterCountdown(secondsRemaining: seconds))
        case .autoEnterCountdownCancelled, .autoEnterCountdownFinished:
            StatusOverlayController.shared.hide()
        case .idleAutoPaused:
            let secs = Int(event.idleAutoPaused?.seconds ?? 0)
            isIdleAutoPaused = true
            isPaused = true
            StatusOverlayController.shared.showIdleTimeoutAnimation(seconds: secs)
        case .idleAutoResumed:
            isIdleAutoPaused = false
            StatusOverlayController.shared.hideIdleResumeWidget()
            applyLocalEffectivePauseState()
            if !isPaused {
                StatusOverlayController.shared.flash(state: .resumed)
            }
        case .correctionDialogRequested:
            let last = event.correctionDialogRequest?.last_transcript ?? ""
            CorrectionDialog.shared.present(lastTranscript: last) { intended in
                self.udsClient.sendCommandWithData(
                    "LogCorrection",
                    ["intended": intended]
                )
            }
        case .focusedAppChanged:
            // Idempotent echo — daemon confirms it accepted our app
            // bundle id push. No UI action needed; logged in
            // statemonitor.log for debugging.
            log("daemon acknowledged focused app: \(event.focusedApp?.bundle_id ?? "nil")")
        case .masterPauseChanged:
            if let v = event.masterPause?.master_paused {
                isMasterPaused = v
                if v {
                    isPaused = true
                } else {
                    isIdleAutoPaused = false
                    applyLocalEffectivePauseState()
                }
            }
        case .resumedAppsChanged:
            if let bundles = event.resumedApps?.bundles {
                resumedBundleIds = Set(bundles)
                applyLocalEffectivePauseState()
            }
        case .pauseScopeToggled:
            // Explicit chord feedback: say exactly what was toggled.
            // This flash intentionally arrives after (and replaces) the
            // generic Paused/Resumed flash from the effective-state
            // events the same chord press may have emitted.
            guard let info = event.pauseScope else { break }
            switch info.scope {
            case "master":
                StatusOverlayController.shared.flash(
                    state: .pauseScope(target: "everywhere", paused: info.paused))
            case "app":
                let target = appDisplayName(forBundleId: info.bundle_id)
                StatusOverlayController.shared.flash(
                    state: .pauseScope(target: target, paused: info.paused))
            default:
                StatusOverlayController.shared.flash(state: .pauseScopeNoApp, duration: 2.2)
            }
        case .longRecordingWarning:
            let capMinutes = Int(event.longRecording?.cap_secs ?? 300) / 60
            StatusOverlayController.shared.flash(
                state: .longRecording(capMinutes: capMinutes), duration: 3.0)
        case .pauseSourceChanged:
            guard let info = event.pauseSource else { break }
            if info.paused {
                autoPauseSources.insert(info.source)
            } else {
                autoPauseSources.remove(info.source)
            }
            if info.paused {
                let reason: String
                switch info.source {
                case "mic_conflict":
                    reason = "\(info.detail ?? "Another app") is using the mic"
                case "audio_output":
                    reason = "Audio playing"
                default:
                    reason = info.detail ?? "Paused automatically"
                }
                pauseReason = reason
                // Arrives after the generic Paused flash — replaces it
                // with the explanatory copy. Not during the reconnect
                // burst, which only re-states state.
                if !isInitialSync { StatusOverlayController.shared.flash(
                    state: .pausedExternal(reason: reason), duration: 2.5) }
            } else if autoPauseSources.isEmpty {
                pauseReason = nil
            }
        default:
            break
        }
    }

    /// Resolve a bundle id to a human-readable app name for overlay
    /// copy ("Resumed · Safari"). Falls back to the bundle id's last
    /// component when the app isn't running anymore.
    private func appDisplayName(forBundleId bundleId: String?) -> String {
        guard let bundleId else { return "app" }
        if let name = NSRunningApplication.runningApplications(withBundleIdentifier: bundleId)
            .first?.localizedName
        {
            return name
        }
        return bundleId.components(separatedBy: ".").last ?? bundleId
    }
}
