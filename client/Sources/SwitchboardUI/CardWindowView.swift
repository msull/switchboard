import SwiftUI
import SwitchboardClientCore
import SwitchboardProtocol

/// One window on one session (§7.2): the mode row, the content for the
/// mode, and a banner when the host is away or the session is gone.
/// Closing it releases its watch and nothing else; a session is never
/// ended from here.
public struct CardWindowView: View {
    @Bindable var model: BrowserModel
    public let request: CardWindowRequest
    @State private var mode: ViewMode = .compact
    /// The text scale: window state, so it survives a mode switch and
    /// goes with the window, and a new window starts at 1.
    @State private var screenScale = ScreenScale.initial
    @Environment(\.openWindow) private var openWindow
    @Environment(\.scenePhase) private var scenePhase
    /// The system's way to open a link, which is Safari for a web page:
    /// this view's own environment, not the one it hands its content.
    @Environment(\.openURL) private var openInSystem
    /// A link tapped in the card, waiting on where to open it.
    @State private var askedLink: AskedLink?
    /// The window's height, which the side panes scale with.
    @State private var windowHeight: CGFloat = 0
    /// This card's side panes, kept for its session: saved as a pane
    /// opens, closes or changes, and when a slider is let go.
    @State private var paneSettings = PaneSettings.standard
    @State private var settingsOpen = false

    /// In a board tile rather than a window of its own: the window
    /// registry and the launch log are left alone, and the header
    /// drops the buttons the board carries.
    public let embedded: Bool
    /// Whether the card has its side panes: a window of its own does, a
    /// board's grid tile does not, and the card a board's carousel
    /// shows does while it is the one shown.
    public let panes: Bool

    public init(model: BrowserModel, request: CardWindowRequest, embedded: Bool = false, panes: Bool? = nil) {
        self.model = model
        self.request = request
        self.embedded = embedded
        self.panes = panes ?? !embedded
    }

    private var item: UnifiedSession? {
        model.store.sessions.first { $0.ref == request.ref }
    }

    private var standing: CardStanding {
        CardStanding.of(request.ref, in: model.store, removed: model.removed)
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            header
            if let banner = standing.banner {
                Label(banner, systemImage: standing == .removed ? "trash" : "wifi.slash")
                    .font(.callout)
                    .padding(8)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
            }
            if let item {
                modeRow(for: item.session.kind)
                content(item)
                if item.session.kind == .claude {
                    ControlBar(
                        model: model, ref: item.ref, session: item.session,
                        enabled: standing.controlsEnabled, scope: model.scope(for: item.ref))
                }
            } else {
                Spacer()
            }
        }
        .padding()
        .navigationTitle(item?.session.name ?? "Session")
        // A tap on a file the agent named or on a web link asks where to
        // open it; any other link goes to the system. A card with no
        // panes has one place for a file, so it does not ask.
        .environment(\.openURL, OpenURLAction { url in
            guard let link = AskedLink.asked(url, serverID: request.ref.serverID, project: item?.session.project)
            else { return .systemAction }
            if case .file = link, !panes {
                openApart(link)
            } else {
                askedLink = link
            }
            return .handled
        })
        .confirmationDialog(
            askedLink?.title ?? "Open the link",
            isPresented: Binding(get: { askedLink != nil }, set: { if !$0 { askedLink = nil } }),
            titleVisibility: .visible, presenting: askedLink
        ) { link in
            if panes {
                Button("In the left pane") { openBeside(link, leading: true) }
                Button("In the right pane") { openBeside(link, leading: false) }
            }
            Button("In its own window") { openApart(link) }
            if case .web(let url) = link {
                Button("In Safari") { openInSystem(url) }
            }
        }
        .onAppear {
            mode = model.mode(for: request.id)
            if panes { paneSettings = model.panes(for: request.ref) }
            guard !embedded else { return }
            LaunchLog.note("card \(request.id) appeared")
            model.windowAppeared(request)
        }
        .onDisappear {
            guard !embedded else { return }
            LaunchLog.note("card \(request.id) disappeared")
            model.windowClosed(request)
        }
        .onChange(of: scenePhase) { _, phase in
            if !embedded { LaunchLog.note("card \(request.id) phase \(phase)") }
        }
        .onChange(of: mode) { _, new in model.setMode(new, for: request.id) }
        // A carousel's card gains its panes as it is turned to, with
        // whatever the session's own window last left them as.
        .onChange(of: panes) { _, now in
            if now { paneSettings = model.panes(for: request.ref) }
        }
        .onChange(of: model.paneNudges[request.ref]) {
            if panes { paneSettings = model.panes(for: request.ref) }
        }
        .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { windowHeight = $0 }
        .onChange(of: paneSettings.filesOpen) { savePanes() }
        .onChange(of: paneSettings.slotOpen) { savePanes() }
        .onChange(of: paneSettings.slot) { savePanes() }
        .onChange(of: paneSettings.leadingPane) { savePanes() }
        .onChange(of: paneSettings.hideUnchanged) { savePanes() }
        .sidePane(.leading, shown: panes && paneSettings.filesOpen, tilt: paneSettings.tilt) {
            if panes && paneSettings.filesOpen, let item {
                slotPane(item, content: $paneSettings.leadingPane, factor: paneSettings.leading)
            }
        }
        .sidePane(.trailing, shown: panes && paneSettings.slotOpen, tilt: paneSettings.tilt) {
            if panes && paneSettings.slotOpen, let item {
                slotPane(item, content: $paneSettings.slot, factor: paneSettings.trailing)
            }
        }
    }

    /// One side's pane: whatever that side holds, at the size drawn for
    /// it, scaled with the window and by the user's size for the side.
    private func slotPane(_ item: UnifiedSession, content: Binding<SidePane?>, factor: Double) -> some View {
        let files = item.session.kind == .claude || item.session.kind == .codex
        let agent = ItemBoard.agent(cwd: item.session.cwd)
        // A session with no files list, or no items, has the chooser
        // where they would be.
        let empty = (content.wrappedValue == .files && !files) || (content.wrappedValue == .items && agent == nil)
        let drawn = SidePaneLayout.drawn(empty ? nil : content.wrappedValue)
        let size = SidePaneLayout.size(
            width: drawn.width, height: drawn.height, windowHeight: windowHeight, factor: factor)
        return SideSlotPane(
            model: model, owner: item.ref, project: item.session.project, files: files, agent: agent,
            content: content,
            hideUnchanged: $paneSettings.hideUnchanged
        )
        .frame(width: size.width, height: size.height)
    }

    /// Put a tapped link in one of the card's side panes and show the pane.
    private func openBeside(_ link: AskedLink, leading: Bool) {
        note(link)
        if leading {
            paneSettings.leadingPane = link.pane
            paneSettings.filesOpen = true
        } else {
            paneSettings.slot = link.pane
            paneSettings.slotOpen = true
        }
    }

    /// Open a tapped link in a window of its own.
    private func openApart(_ link: AskedLink) {
        switch link {
        case .web(let url):
            model.notePage(url)
            openWindow(value: WebWindowRequest(url: url))
        case .file(let ref, let line):
            openWindow(value: model.fileWindowRequest(for: ref, line: line))
        }
    }

    /// Remember a link sent to a pane, and the line a file link named,
    /// which the pane's file view scrolls to as a window's does.
    private func note(_ link: AskedLink) {
        switch link {
        case .web(let url): model.notePage(url)
        case .file(let ref, let line): model.showFile(ref, line: line)
        }
    }

    private func savePanes() {
        guard panes else { return }
        model.setPanes(paneSettings, for: request.ref)
    }

    private func paneButton(_ symbol: String, open: Binding<Bool>, label: String, help: String) -> some View {
        Button {
            open.wrappedValue.toggle()
        } label: {
            Image(systemName: symbol)
                .font(.caption)
        }
        .buttonStyle(.bordered)
        .buttonBorderShape(.circle)
        .controlSize(.mini)
        .tint(open.wrappedValue ? .accentColor : nil)
        .accessibilityLabel(label)
        .help(help)
    }


    private var header: some View {
        HStack {
            VStack(alignment: .leading) {
                Text(item?.session.name ?? request.ref.recordID).font(.title2.bold())
                if let item {
                    Text("\(item.session.kind.rawValue) · \(item.session.card)")
                        .font(.caption).foregroundStyle(.secondary)
                }
            }
            Spacer(minLength: 4)
            if let item {
                SourceLabel(name: item.serverName, stale: item.stale, size: .small)
            }
            if !panes {
                EmptyView()
            } else {
            // The rest, used less, behind one button so the row stays
            // short on a narrow card; first in the row, so what it opens
            // stays clear of the right pane, which turns in front of
            // the window's right edge.
            Menu {
                Button {
                    openWindow(id: PromptWindow.id, value: PromptWindow.value)
                } label: {
                    Label("Prompt window", systemImage: "text.alignleft")
                }
                Button {
                    LaunchLog.note("card \(request.id) sessions button opens main")
                    openWindow(id: MainWindow.id, value: MainWindow.value)
                } label: {
                    Label("Sessions", systemImage: "rectangle.grid.2x2")
                }
                Divider()
                Button {
                    settingsOpen = true
                } label: {
                    Label("Card settings…", systemImage: "slider.horizontal.3")
                }
            } label: {
                Image(systemName: "ellipsis")
                    .font(.caption)
            }
            .buttonStyle(.bordered)
            .buttonBorderShape(.circle)
            .controlSize(.mini)
            .accessibilityLabel("More")
            // A sheet, centred on the card, rather than a popover at the
            // button, which the right pane covered.
            .sheet(isPresented: $settingsOpen) {
                CardSettings(settings: $paneSettings, save: savePanes) {
                    settingsOpen = false
                }
            }
            PinToBoardMenu(model: model, item: .session(request.ref), name: item?.session.name ?? "Board")
            paneButton("sidebar.left", open: $paneSettings.filesOpen, label: "Left pane",
                       help: "The edited files, a file or another session, on the card's left")
            paneButton("sidebar.right", open: $paneSettings.slotOpen, label: "Right pane",
                       help: "A file, another session or the edited files, on the card's right")
            }
        }
    }

    private func modeRow(for kind: SessionKind) -> some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                // The pills never wrap: when the titles do not fit the
                // width, the row is icons instead.
                ViewThatFits(in: .horizontal) {
                    modeButtons(for: kind, titled: true)
                    modeButtons(for: kind, titled: false)
                }
                Spacer(minLength: 0)
                if mode.scalable {
                    scaleControl
                }
            }
        }
    }

    private func modeButtons(for kind: SessionKind, titled: Bool) -> some View {
        HStack(spacing: 4) {
            ForEach(ViewMode.offered(for: kind)) { offered in
                Button {
                    mode = offered
                } label: {
                    if titled {
                        Text(offered.title)
                    } else {
                        Image(systemName: offered.symbol)
                    }
                }
                .buttonStyle(.bordered)
                .controlSize(.mini)
                .tint(offered == mode ? .accentColor : nil)
                .disabled(!standing.controlsEnabled)
                .accessibilityLabel(offered.title)
                .help(offered.title)
            }
        }
        // The full width is what `ViewThatFits` must measure; a pill
        // that could shrink by truncating its title would always fit.
        .fixedSize(horizontal: true, vertical: false)
    }

    private var scaleControl: some View {
        ScaleControl(scale: $screenScale)
    }

    @ViewBuilder
    private func content(_ item: UnifiedSession) -> some View {
        switch mode {
        case .compact:
            CompactDetailView(item: item)
        case .screen:
            ScreenView(model: model, ref: item.ref, scale: screenScale)
        case .lastResponse:
            LastResponseView(model: model, ref: item.ref, window: request.id)
                .environment(\.textScale, screenScale)
        case .conversation:
            ConversationView(model: model, ref: item.ref, window: request.id)
                .environment(\.textScale, screenScale)
        case .runOutput:
            RunOutputView(model: model, ref: item.ref, scale: screenScale)
        }
    }
}

/// A text scale: a small readout that opens a slider and the snap
/// sizes, kept out of the window's bottom edge where the system's own
/// controls sit.
struct ScaleControl: View {
    @Binding var scale: Double
    @State private var popover = false

    var body: some View {
        Button {
            popover.toggle()
        } label: {
            Label(ScreenScale.label(scale), systemImage: "textformat.size")
                .font(.caption2.monospacedDigit())
        }
        .buttonStyle(.bordered)
        .controlSize(.mini)
        .accessibilityLabel("Text size")
        .popover(isPresented: $popover) {
            VStack(spacing: 12) {
                HStack(spacing: 6) {
                    Image(systemName: "textformat.size.smaller")
                    Slider(value: $scale, in: ScreenScale.range)
                    Image(systemName: "textformat.size.larger")
                }
                .foregroundStyle(.secondary)
                HStack(spacing: 6) {
                    ForEach(ScreenScale.presets, id: \.self) { preset in
                        Button(ScreenScale.label(preset)) { scale = preset }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .fixedSize()
                            .tint(preset == scale ? .accentColor : nil)
                    }
                }
            }
            .padding()
            .frame(width: 440)
        }
    }
}

/// The time of a wire millisecond stamp, short.
func clock(_ ms: UInt64?) -> String? {
    ms.map { Date(timeIntervalSince1970: Double($0) / 1000).formatted(date: .omitted, time: .shortened) }
}

/// The controls of a Claude Code session (§4.5): the prompt, the
/// folder question answered, and a resume for one that is not running,
/// which spends a turn and so asks first. On a host that keeps a draft
/// the field is the host's Prompt Box editor: what is typed replaces
/// its text, dictation goes to it as speech events, and its tools
/// (undo, redo, the last sentence deleted, clear, the AI pass) sit in
/// the row above; on an older host the field is the device's own and
/// dictation lands in it as text. Only a device with the control scope
/// can use any of it.
struct ControlBar: View {
    @Bindable var model: BrowserModel
    let ref: SessionRef
    let session: SessionView
    let enabled: Bool
    let scope: Scope?
    @State private var busy = false
    @State private var note: String?
    @State private var confirmResume = false
    @State private var confirmRestart = false
    @Environment(\.openWindow) private var openWindow
    /// This window, to the microphone.
    @State private var window = UUID()
    private var dictation: Dictation { model.dictation }
    private var listening: Bool { model.isDictating(ref) }
    /// The field's text when dictation started, on a host without a
    /// draft: what is heard goes after it, revised in place.
    @State private var typedBeforeDictation = ""

    private var canControl: Bool { enabled && scope == .control && !busy }
    private var hosted: Bool { model.hasDraft(ref) }
    private var hostDraft: DraftView? { hosted ? model.drafts[ref] : nil }
    /// The field is the model's, so the keys panel edits the same text
    /// and caret this bar shows.
    private var field: EditField { model.field(ref) }
    private var empty: Bool { field.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty }

    var body: some View {
        @Bindable var field = field
        VStack(alignment: .leading, spacing: 6) {
            if scope != .control {
                Text("This device reads only. Raise its scope on the host.")
                    .font(.caption).foregroundStyle(.secondary)
            } else {
                if session.trustQuestion || (session.liveness != .running && (session.resumeID != nil || restartable)) {
                HStack(spacing: 8) {
                    if session.trustQuestion {
                        Button("Trust this folder") { run { await model.trust(ref) } }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.small)
                            .disabled(!canControl)
                    }
                    if session.liveness != .running, session.resumeID != nil {
                        Button("Resume…") { confirmResume = true }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(!canControl)
                            .confirmationDialog(
                                "Resume spends a turn", isPresented: $confirmResume, titleVisibility: .visible
                            ) {
                                Button("Resume") { run { await model.resume(ref) } }
                            }
                    }
                    // A standing agent starts over rather than
                    // resuming: its memory is its files.
                    if session.liveness != .running, restartable {
                        Button("Restart…") { confirmRestart = true }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                            .disabled(!canControl)
                            .confirmationDialog(
                                "Restart starts the agent in a fresh session and spends a turn",
                                isPresented: $confirmRestart, titleVisibility: .visible
                            ) {
                                Button("Restart") { run { await model.restart(ref) } }
                            }
                    }
                }
                }
                // The editor's tools sit over the field, at its left,
                // away from Send so a tap at one is not the other; the
                // keys panel, used often, at the row's right.
                HStack(spacing: 2) {
                    if hosted { DraftTools(draft: hostDraft, enabled: canControl, apply: tool) }
                    Spacer(minLength: 0)
                    Button {
                        openWindow(id: KeysWindow.id, value: KeysWindow.value)
                    } label: {
                        Image(systemName: "keyboard").frame(width: 28, height: 22)
                    }
                    .buttonStyle(.plain)
                    .foregroundStyle(.secondary)
                    .accessibilityLabel("Keys panel")
                    .help("The keys panel: punctuation, breaks and caret moves for the prompt, by touch")
                }
                HStack(spacing: 8) {
                    HStack(alignment: .bottom, spacing: 6) {
                        Button {
                            if !listening { typedBeforeDictation = field.text }
                            Task { await model.toggleDictation(ref, from: window) }
                        } label: {
                            Image(systemName: listening ? "waveform" : "mic.fill")
                                .symbolEffect(.variableColor.iterative, isActive: listening)
                                .frame(width: 22, height: 22)
                        }
                        .buttonStyle(.plain)
                        .foregroundStyle(listening ? AnyShapeStyle(.red) : AnyShapeStyle(.secondary))
                        .disabled(!canControl)
                        .accessibilityLabel(listening ? "Stop dictation" : "Dictate")
                        TextField("Message", text: $field.text, selection: $field.selection, axis: .vertical)
                            .lineLimit(2...5)
                            .textFieldStyle(.plain)
                            .onSubmit(send)
                            .disabled(!canControl)
                    }
                    .padding(.horizontal, 10)
                    .padding(.vertical, 8)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 12))
                    // A run started away from the button, by a held
                    // controller trigger, keeps what was typed too.
                    .onChange(of: listening) { _, on in
                        if on, dictation.heard.isEmpty { typedBeforeDictation = field.text }
                    }
                    .onChange(of: dictation.heard) { _, heard in
                        guard !hosted, model.dictating == ref else { return }
                        field.set(Dictation.joined(typedBeforeDictation, heard))
                    }
                    .onChange(of: field.text) { _, text in
                        if hosted { model.fieldEdited(ref) } else { localEdited(text) }
                    }
                    .onChange(of: field.note) { _, trouble in
                        if let trouble { note = trouble }
                    }
                    .onChange(of: dictation.problem) { _, problem in
                        if let problem, model.dictating == ref { note = problem }
                    }
                    Button(action: send) {
                        Image(systemName: "paperplane.fill")
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(!canControl || empty)
                    .accessibilityLabel("Send")
                }
                DraftTools.captionLine(note ?? hostDraft.flatMap(DraftTools.caption))
            }
        }
        .task(id: hosted) {
            guard hosted else { return }
            await model.holdDraft(ref)
        }
        .onDisappear {
            model.dictationWindowClosed(window)
            if hosted { Task { await model.releaseDraft(ref) } }
        }
    }

    /// An edit by hand on a host without a draft, while listening: the
    /// text is the field's now, and what is heard next goes after it.
    /// The live utterance goes on revising when it is still whole at
    /// the end.
    private func localEdited(_ draft: String) {
        guard listening, draft != Dictation.joined(typedBeforeDictation, dictation.heard)
        else { return }
        let live = dictation.live.trimmingCharacters(in: .whitespaces)
        if !live.isEmpty, draft.hasSuffix(live) {
            typedBeforeDictation = String(draft.dropLast(live.count))
            dictation.absorb(keepingLive: true)
        } else {
            typedBeforeDictation = draft
            dictation.absorb(keepingLive: false)
        }
    }

    private func tool(_ tool: DraftTool) {
        busy = true
        note = nil
        Task {
            await dictation.settle()
            let outcome = await model.draftAction(ref, tool)
            note = outcome.note
            busy = false
        }
    }

    /// The session is a standing agent, which a host starts afresh.
    private var restartable: Bool { ItemBoard.agent(cwd: session.cwd) != nil }

    private func send() {
        model.stopDictation(ref)
        guard !empty, canControl else { return }
        if hosted {
            busy = true
            note = nil
            Task {
                let outcome = await model.sendField(ref)
                note = outcome.note
                busy = false
            }
            return
        }
        let text = field.text.trimmingCharacters(in: .whitespacesAndNewlines)
        run {
            let outcome = await model.send(ref, text: text)
            if outcome == .accepted { field.set("") }
            return outcome
        }
    }

    private func run(_ command: @escaping () async -> CommandOutcome) {
        busy = true
        note = nil
        Task {
            let outcome = await command()
            note = outcome.note
            busy = false
        }
    }
}

/// The editor's tools on a draft, as icons: undo, redo, the last
/// sentence deleted, clear, and the AI pass where the host has a key.
struct DraftTools: View {
    let draft: DraftView?
    let enabled: Bool
    let apply: (DraftTool) -> Void

    var body: some View {
        HStack(spacing: 2) {
            button(.undo, "arrow.uturn.backward", "Undo", on: draft?.canUndo ?? false)
            button(.redo, "arrow.uturn.forward", "Redo", on: draft?.canRedo ?? false)
            button(.deleteSentence, "delete.left", "Delete the last sentence", on: !(draft?.text.isEmpty ?? true))
            button(.clear, "xmark.circle", "Clear", on: !(draft?.text.isEmpty ?? true))
            if draft?.busy == true {
                ProgressView().controlSize(.small).frame(width: 28, height: 22)
            } else {
                button(.cleanUp, "sparkles", "Clean up with AI", on: draft?.ai ?? false)
            }
        }
    }

    private func button(_ tool: DraftTool, _ symbol: String, _ label: String, on: Bool) -> some View {
        Button { apply(tool) } label: {
            Image(systemName: symbol).frame(width: 28, height: 22)
        }
        .buttonStyle(.plain)
        .foregroundStyle(on && enabled ? AnyShapeStyle(.primary) : AnyShapeStyle(.tertiary))
        .disabled(!on || !enabled)
        .accessibilityLabel(label)
        .help(label)
    }

    /// What the line under the field says of a draft: a trouble, or
    /// the AI pass running; listening and finishing are the field's
    /// own business and say nothing.
    static func caption(_ draft: DraftView) -> String? {
        switch draft.status {
        case "degraded", "error": return draft.statusText ?? draft.status
        default: return draft.busy ? "The AI pass is running on the host." : nil
        }
    }

    /// The line under the field, one line tall whether or not it has
    /// something to say, so a note never shifts the field.
    static func captionLine(_ text: String?) -> some View {
        Text(text ?? " ")
            .font(.caption)
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// The window's text scale, handed down to the prose views so every
/// line in them sizes off the one control.
private struct TextScaleKey: EnvironmentKey {
    static let defaultValue = ScreenScale.initial
}

extension EnvironmentValues {
    var textScale: Double {
        get { self[TextScaleKey.self] }
        set { self[TextScaleKey.self] = newValue }
    }
}

/// The prose fonts at a scale.
enum Scaled {
    static func prose(_ scale: Double) -> Font { .system(size: ScreenScale.prosePoints * scale) }
    static func callout(_ scale: Double) -> Font { .system(size: ScreenScale.calloutPoints * scale) }
    static func caption(_ scale: Double) -> Font { .system(size: ScreenScale.captionPoints * scale) }
    static func caption2(_ scale: Double) -> Font { .system(size: ScreenScale.caption2Points * scale) }
    static func mono(_ scale: Double) -> Font {
        .system(size: ScreenScale.captionPoints * scale, design: .monospaced)
    }
}

/// Text the agent wrote: its inline Markdown read where it parses and
/// shown plain where it does not, and its tables laid out as grids.
struct AgentText: View {
    let text: String
    /// The files the host found named in `text`, made links.
    var links: [LinkView] = []
    @Environment(\.textScale) private var scale

    var body: some View {
        let segments = MarkdownTable.split(FileLinks.linked(text, links))
        VStack(alignment: .leading, spacing: 10) {
            ForEach(Array(segments.enumerated()), id: \.offset) { _, segment in
                switch segment {
                case .prose(let prose):
                    Text(Self.inline(prose))
                        .font(Scaled.prose(scale))
                        .textSelection(.enabled)
                case .table(let table):
                    MarkdownTableView(table: table)
                }
            }
        }
    }

    /// The text with its inline marks read, or as written when they
    /// do not parse.
    static func inline(_ text: String) -> AttributedString {
        (try? AttributedString(
            markdown: text,
            options: AttributedString.MarkdownParsingOptions(interpretedSyntax: .inlineOnlyPreservingWhitespace)))
            ?? AttributedString(text)
    }
}

/// The last turn's answer, live through the conversation watch held
/// while the view is on screen (§4.3: a projection of the conversation).
struct LastResponseView: View {
    @Bindable var model: BrowserModel
    let ref: SessionRef
    /// The window, which a controller's scroll stick names.
    let window: UUID
    @Environment(\.textScale) private var scale
    /// Where the scroll stick last put the view, and where it stands.
    @State private var position = ScrollPosition()
    @State private var box = ScrollBox()

    var body: some View {
        Group {
            if let last = model.lastResponses[ref] {
                if last.n == 0 {
                    placeholder("No response yet.")
                } else {
                    ScrollViewReader { proxy in
                        ScrollView {
                            VStack(alignment: .leading, spacing: 8) {
                                HStack {
                                    Text("Turn \(last.n) of \(last.total)")
                                    if let at = clock(last.endMs) { Text("· \(at)") }
                                    if last.truncated { Text("· cut at the host's cap") }
                                }
                                .font(Scaled.caption(scale)).foregroundStyle(.secondary)
                                AgentText(text: last.text, links: last.links)
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                Color.clear.frame(height: 1).id("end")
                            }
                        }
                        .scrollPosition($position)
                        .onScrollGeometryChange(for: [CGFloat].self) {
                            [$0.contentOffset.y, $0.contentSize.height - $0.containerSize.height]
                        } action: { _, now in
                            box.y = now[0]
                            box.end = now[1]
                        }
                        .onChange(of: last) { _, _ in proxy.scrollTo("end", anchor: .bottom) }
                        .onAppear {
                            model.stick.register(window) { event in
                                if case .move(let points, _) = event {
                                    position.scrollTo(y: box.moved(by: points))
                                }
                            }
                        }
                        .onDisappear { model.stick.unregister(window) }
                    }
                }
            } else {
                placeholder("No conversation: the session has not started one, or is not a Claude Code session.")
            }
        }
        .task(id: ref) {
            await model.watchConversation(ref)
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
            await model.unwatchConversation(ref)
        }
    }

    private func placeholder(_ text: String) -> some View {
        VStack {
            Spacer()
            Text(text).foregroundStyle(.secondary).multilineTextAlignment(.center)
            Spacer()
        }
        .frame(maxWidth: .infinity)
    }
}

/// The conversation by turn: the prompt, the activity folded under a
/// line, the answer; earlier pages load above, and the end follows the
/// host's `changed` (§4.3).
struct ConversationView: View {
    @Bindable var model: BrowserModel
    let ref: SessionRef
    /// The window, whose place in the conversation is kept.
    let window: UUID
    @State private var loading = false
    /// Where the view stands: following the end, or released with a
    /// turn at the top, and the folds open. Seeded from the window's
    /// saved place and kept across merges and reconnects; a turn's id
    /// is its number, so a page replacing the turns under the view
    /// keeps the one at the top in place.
    @State private var place: ConversationPlace?
    /// The turn at the top of the view, read from the turns the scroll
    /// view reports on screen. Read only: a position bound to the
    /// scroll view would be re-applied as the content grows, moving the
    /// view up to the turn it last held there.
    @State private var top: Int?
    /// The end marker is on screen, as the scroll view reports it.
    @State private var atEnd = true
    /// Where a controller's scroll stick last put the view, and where
    /// the view stands. The position is only ever told a point: one
    /// bound to a row would be applied again as the content grows.
    @State private var position = ScrollPosition()
    @State private var box = ScrollBox()

    /// The ids in the scroll target layout that are not turns.
    private static let earlierID = 0
    private static let endID = Int.max

    var body: some View {
        Group {
            if let conversation = model.conversations[ref] {
                ScrollViewReader { proxy in
                    ScrollView {
                        VStack(alignment: .leading, spacing: 0) {
                            LazyVStack(alignment: .leading, spacing: 14) {
                                if conversation.hasEarlier {
                                    Button {
                                        loading = true
                                        let keep = conversation.firstHeld
                                        Task {
                                            await model.loadEarlier(ref)
                                            // The turns go in above; the one that was
                                            // at the top stays there.
                                            if let keep { proxy.scrollTo(keep, anchor: .top) }
                                            loading = false
                                        }
                                    } label: {
                                        Label(
                                            "Earlier turns (\((conversation.firstHeld ?? 1) - 1) before)",
                                            systemImage: "arrow.up")
                                    }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                    .disabled(loading)
                                    .id(Self.earlierID)
                                }
                                ForEach(conversation.turns) { turn in
                                    TurnRow(
                                        model: model, ref: ref, turn: turn,
                                        open: fold(turn.n),
                                        openActivity: { index in fold(ActivityKey(turn: turn.n, index: index)) })
                                }
                            }
                            .scrollTargetLayout()
                            // The end: a tall marker, so that whatever the
                            // view's insets are, a scroll to it reaches it.
                            // It sits outside the lazy stack, which would
                            // make and drop it as the view moves and lose
                            // its reports.
                            Color.clear.frame(height: ConversationPlace.endSlack)
                                .id(Self.endID)
                                .onScrollVisibilityChange(threshold: 0.02) { visible in atEnd = visible }
                        }
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }
                    .scrollPosition($position)
                    .onScrollGeometryChange(for: [CGFloat].self) {
                        [$0.contentOffset.y, $0.contentSize.height - $0.containerSize.height]
                    } action: { _, now in
                        box.y = now[0]
                        box.end = now[1]
                    }
                    .onScrollTargetVisibilityChange(idType: Int.self, threshold: 0.01) { ids in
                        top = ids.filter { $0 != Self.earlierID }.min()
                        if ids.isEmpty { note("no rows on screen atEnd=\(atEnd)") }
                    }
                    // Following is a mode, not a position: the view is held
                    // at the end and cannot be dragged off it, so a row
                    // growing under the finger or a glance that lands on
                    // the content never leaves it behind. The button at
                    // the right edge releases it.
                    .scrollDisabled(following)
                    // The view opens at the end, laid out from the bottom
                    // rather than scrolled there across rows not yet
                    // measured; and the field under the view growing
                    // shrinks the view, where the end stays in view.
                    .defaultScrollAnchor(.bottom)
                    .defaultScrollAnchor(.bottom, for: .sizeChanges)
                    // Following, the end is kept on screen whatever grows
                    // after a scroll landed: a new turn's row laid out
                    // late, a tool call added to it, a fold opened.
                    .onChange(of: atEnd) { _, visible in
                        if following, !visible {
                            note("pull")
                            proxy.scrollTo(Self.endID, anchor: .bottom)
                        }
                    }
                    .onChange(of: conversation) { _, new in
                        note(
                            "page held=\(new.firstHeld ?? 0)-\(new.lastHeld ?? 0) total=\(new.total) "
                                + "top=\(top.map(String.init) ?? "none") atEnd=\(atEnd)")
                        if following { proxy.scrollTo(Self.endID, anchor: .bottom) }
                    }
                    .onScrollPhaseChange { _, phase in
                        // A scroll still decelerating when the end was asked
                        // for overrides it; it is asked for again at rest.
                        if phase == .idle, following, !atEnd {
                            proxy.scrollTo(Self.endID, anchor: .bottom)
                        }
                    }
                    .overlay(alignment: .trailing) {
                        if following {
                            Button {
                                note("release")
                                place?.following = false
                            } label: {
                                Image(systemName: "arrow.up.and.down")
                            }
                            .buttonStyle(.bordered)
                            .buttonBorderShape(.circle)
                            .controlSize(.small)
                            .accessibilityLabel("Scroll the conversation")
                            .padding(.trailing, 6)
                        }
                    }
                    .overlay(alignment: .bottom) {
                        if !following {
                            Button {
                                note("follow")
                                place?.following = true
                                withAnimation { proxy.scrollTo(Self.endID, anchor: .bottom) }
                            } label: {
                                Image(systemName: "ellipsis")
                            }
                            .buttonStyle(.bordered)
                            .buttonBorderShape(.circle)
                            .controlSize(.small)
                            .accessibilityLabel("Follow the end of the conversation")
                            .padding(.bottom, 6)
                        }
                    }
                    .onAppear {
                        restore(conversation, proxy)
                        // The stick scrolls, and held all the way over
                        // releases the view from the end as the button at
                        // the edge does; pressed in, it follows the end
                        // again.
                        model.stick.register(window) { event in
                            switch event {
                            case .move(let points, let full):
                                // Only a stick held all the way over
                                // leaves the end: one that rests a
                                // little off centre must not.
                                if following {
                                    guard full else { return }
                                    note("release by stick")
                                    place?.following = false
                                }
                                position.scrollTo(y: box.moved(by: points))
                            case .pressed:
                                guard !following else { return }
                                note("follow by stick")
                                place?.following = true
                                withAnimation { proxy.scrollTo(Self.endID, anchor: .bottom) }
                            }
                        }
                    }
                    .onDisappear { model.stick.unregister(window) }
                    .onChange(of: conversation.resumeID) { _, _ in restore(conversation, proxy) }
                    .onChange(of: top) { _, new in
                        if let new { place?.turn = new }
                    }
                }
            } else {
                VStack {
                    Spacer()
                    Text("No conversation: the session has not started one, or is not a Claude Code session.")
                        .foregroundStyle(.secondary).multilineTextAlignment(.center)
                    Spacer()
                }
                .frame(maxWidth: .infinity)
                .onAppear { note("no conversation") }
            }
        }
        .task(id: ref) {
            await model.watchConversation(ref)
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
            await model.unwatchConversation(ref)
        }
        .onChange(of: place?.openTurns) { _, _ in remember() }
        .onChange(of: place?.openActivities) { _, _ in remember() }
        .onDisappear { remember() }
    }

    /// The mode: at the end, moving with the host, until released.
    private var following: Bool { place?.following ?? true }

    /// Put the view where the window stood: the end it follows, or
    /// the turn it had at the top, when that turn is still held.
    private func restore(_ conversation: ConversationState, _ proxy: ScrollViewProxy) {
        let saved = place ?? model.place(for: window) ?? ConversationPlace(resumeID: conversation.resumeID)
        let fitted = saved.fitted(to: conversation)
        place = fitted
        note(
            "restore target=\(fitted.target(in: conversation).map(String.init) ?? "end") "
                + "held=\(conversation.firstHeld ?? 0)-\(conversation.lastHeld ?? 0)")
        if let turn = fitted.target(in: conversation) {
            proxy.scrollTo(turn, anchor: .top)
        } else {
            proxy.scrollTo(Self.endID, anchor: .bottom)
        }
    }

    private func remember() {
        if let place { model.setPlace(place, for: window) }
    }

    /// The device's launch log is the only view of a scroll the Mac has.
    private func note(_ line: String) {
        LaunchLog.note("conv \(window.uuidString.prefix(4)) \(line)")
    }

    private func fold(_ turn: Int) -> Binding<Bool> {
        Binding(
            get: { place?.openTurns.contains(turn) ?? false },
            set: { open in
                if open { place?.openTurns.insert(turn) } else { place?.openTurns.remove(turn) }
            })
    }

    private func fold(_ key: ActivityKey) -> Binding<Bool> {
        Binding(
            get: { place?.openActivities.contains(key) ?? false },
            set: { open in
                if open { place?.openActivities.insert(key) } else { place?.openActivities.remove(key) }
            })
    }
}

/// One turn: the prompt, the activity behind a disclosure, the answer.
struct TurnRow: View {
    @Bindable var model: BrowserModel
    let ref: SessionRef
    let turn: TurnView
    /// The folds, owned by the window so they survive the turn being
    /// replaced under the row.
    @Binding var open: Bool
    let openActivity: (Int) -> Binding<Bool>
    @Environment(\.textScale) private var scale

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(alignment: .firstTextBaseline) {
                Text("\(turn.n)").font(Scaled.caption(scale).monospacedDigit()).foregroundStyle(.secondary)
                Text(turn.user).font(Scaled.prose(scale)).textSelection(.enabled)
                    .padding(8)
                    .background(.quaternary, in: RoundedRectangle(cornerRadius: 8))
                Spacer(minLength: 0)
                if let at = clock(turn.atMs) {
                    Text(at).font(Scaled.caption2(scale)).foregroundStyle(.secondary)
                }
            }
            if !turn.activity.isEmpty {
                DisclosureGroup(isExpanded: $open) {
                    VStack(alignment: .leading, spacing: 4) {
                        ForEach(turn.activity) { activity in
                            ActivityRow(activity: activity, open: openActivity(activity.index))
                        }
                    }
                    .padding(.leading, 8)
                } label: {
                    Text(summary).font(Scaled.caption(scale)).foregroundStyle(.secondary)
                }
                // The page carries the head of each tool call's text;
                // opening the activity fetches the turn whole.
                .onChange(of: open) { _, open in
                    if open, turn.activity.contains(where: \.more) {
                        Task { await model.loadTurn(ref, n: turn.n) }
                    }
                }
            }
            if turn.finalText.isEmpty {
                Text(turn.endMs == nil ? "working…" : "(no answer)")
                    .font(Scaled.callout(scale)).foregroundStyle(.secondary)
            } else {
                AgentText(text: turn.finalText, links: turn.links)
            }
            if turn.truncated {
                Text("Cut at the host's turn cap.").font(Scaled.caption2(scale)).foregroundStyle(.secondary)
            }
        }
    }

    private var summary: String {
        var parts: [String] = []
        if turn.tools > 0 { parts.append("\(turn.tools) tool\(turn.tools == 1 ? "" : "s")") }
        if turn.errors > 0 { parts.append("\(turn.errors) failed") }
        if turn.thinking > 0 { parts.append("thought \(turn.thinking)×") }
        let system = turn.activity.filter { $0.kind == .system }.count
        if system > 0 { parts.append("\(system) system") }
        return parts.isEmpty ? "\(turn.activity.count) steps" : parts.joined(separator: ", ")
    }
}

/// One activity line; a tool call opens on its input and result.
struct ActivityRow: View {
    let activity: ActivityView
    @Binding var open: Bool
    @Environment(\.textScale) private var scale

    var body: some View {
        if let detail = activity.detail {
            DisclosureGroup(isExpanded: $open) {
                VStack(alignment: .leading, spacing: 4) {
                    if !detail.input.isEmpty {
                        Text(detail.input).font(Scaled.mono(scale)).textSelection(.enabled)
                    }
                    if !detail.result.isEmpty {
                        Divider()
                        Text(detail.result).font(Scaled.mono(scale)).textSelection(.enabled)
                    }
                    if activity.more {
                        Text("Loading the rest…").font(Scaled.caption2(scale)).foregroundStyle(.secondary)
                    }
                }
                .padding(.leading, 8)
            } label: {
                line
            }
        } else {
            line
        }
    }

    private var line: some View {
        HStack(alignment: .firstTextBaseline, spacing: 4) {
            Image(systemName: symbol).font(Scaled.caption2(scale))
            Text(AgentText.inline(FileLinks.linked(activity.text ?? activity.line, activity.links)))
                .font(Scaled.callout(scale))
                .foregroundStyle(activity.error ? AnyShapeStyle(.red) : AnyShapeStyle(.primary))
                .textSelection(.enabled)
        }
    }

    private var symbol: String {
        switch activity.kind {
        case .tool: return activity.error ? "xmark.circle" : "wrench"
        case .text: return "text.alignleft"
        case .system: return "gearshape"
        }
    }
}

/// A command's or service's runs and the tail of one run's log, live
/// through a watch on the run chosen (the latest until another is).
struct RunOutputView: View {
    @Bindable var model: BrowserModel
    let ref: SessionRef
    let scale: Double
    @State private var chosen: Int?

    private var runs: [RunView] { model.runs[ref] ?? [] }
    private var current: RunRef? {
        (chosen ?? runs.last?.n).map { RunRef(session: ref, n: $0) }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            if runs.isEmpty {
                VStack {
                    Spacer()
                    Text("No runs yet.").foregroundStyle(.secondary)
                    Spacer()
                }
                .frame(maxWidth: .infinity)
            } else {
                runPicker
                if let current {
                    RunTail(model: model, run: current, scale: scale)
                }
            }
        }
        .task(id: ref) { await model.readRuns(ref) }
    }

    private var runPicker: some View {
        HStack(spacing: 6) {
            Picker("Run", selection: Binding(get: { current?.n ?? 0 }, set: { chosen = $0 })) {
                ForEach(runs) { run in
                    Text("Run \(run.n)").tag(run.n)
                }
            }
            .pickerStyle(.menu)
            .controlSize(.mini)
            if let run = runs.first(where: { $0.n == current?.n }) {
                Text(status(of: run)).font(.caption2).foregroundStyle(.secondary)
            }
        }
    }

    private func status(of run: RunView) -> String {
        var parts: [String] = []
        if let at = clock(run.startedMs) { parts.append("started \(at)") }
        if run.open {
            parts.append("running")
        } else if let exit = run.exit {
            parts.append(exit == 0 ? "exit 0" : "exit \(exit)")
        } else {
            parts.append("ended")
        }
        if !run.artifacts.isEmpty { parts.append("\(run.artifacts.count) files") }
        return parts.joined(separator: " · ")
    }
}

/// The tail of one run's log, watched while on screen.
struct RunTail: View {
    @Bindable var model: BrowserModel
    let run: RunRef
    let scale: Double

    var body: some View {
        Group {
            if let output = model.runOutputs[run] {
                GeometryReader { viewport in
                    ScrollViewReader { proxy in
                        ScrollView([.vertical, .horizontal]) {
                            VStack(alignment: .leading, spacing: 0) {
                                Text(output.text)
                                    .font(.system(size: ScreenScale.basePoints * scale, design: .monospaced))
                                    .textSelection(.enabled)
                                Color.clear.frame(height: 1).id("end")
                            }
                            .frame(minWidth: viewport.size.width, minHeight: viewport.size.height, alignment: .topLeading)
                        }
                        .onChange(of: output.text) { _, _ in proxy.scrollTo("end", anchor: .bottom) }
                        .onAppear { proxy.scrollTo("end", anchor: .bottom) }
                    }
                }
                if output.truncated {
                    Text("Cut at the host's size cap.").font(.caption2).foregroundStyle(.secondary)
                }
            } else {
                VStack {
                    Spacer()
                    Text("No output: the run's log is gone, or has not been read.").foregroundStyle(.secondary)
                    Spacer()
                }
                .frame(maxWidth: .infinity)
            }
        }
        .task(id: run) {
            await model.watchRunOutput(run)
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
            await model.unwatchRunOutput(run)
        }
    }
}

/// The card's fields in full.
struct CompactDetailView: View {
    let item: UnifiedSession

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 8) {
                row("State", item.session.card)
                if let reason = item.session.waitingReason { row("Waiting on", reason) }
                row("Directory", item.session.cwd)
                if let code = item.session.lastExit { row("Last exit", "\(code)") }
                if let ms = item.session.lastStopAtMs {
                    row("Last stop", Date(timeIntervalSince1970: Double(ms) / 1000).formatted())
                }
                if !item.session.pending.isEmpty {
                    row("Pending", item.session.pending.joined(separator: ", "))
                }
                if !item.session.notes.isEmpty {
                    Text("Notes").font(.caption).foregroundStyle(.secondary)
                    Text(item.session.notes).textSelection(.enabled)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func row(_ label: String, _ value: String) -> some View {
        HStack(alignment: .top) {
            Text(label).font(.caption).foregroundStyle(.secondary).frame(width: 90, alignment: .leading)
            Text(value).textSelection(.enabled)
        }
    }
}

/// The pane's text, live through a watch held while the view is on
/// screen; the last read stays up when the host goes away. The text
/// is drawn at the scale the window chose.
struct ScreenView: View {
    @Bindable var model: BrowserModel
    let ref: SessionRef
    let scale: Double

    var body: some View {
        Group {
            if let screen = model.screens[ref] {
                // Both axes scroll, so a line never wraps at a large
                // scale; the text is at least as wide as the viewport
                // and as tall, so a short pane sits at the top left, not
                // centered.
                GeometryReader { viewport in
                    ScrollViewReader { proxy in
                        ScrollView([.vertical, .horizontal]) {
                            VStack(alignment: .leading, spacing: 0) {
                                Text(screen.text)
                                    .font(.system(size: ScreenScale.basePoints * scale, design: .monospaced))
                                    .textSelection(.enabled)
                                Color.clear.frame(height: 1).id("end")
                            }
                            .frame(minWidth: viewport.size.width, minHeight: viewport.size.height, alignment: .topLeading)
                        }
                        .onChange(of: screen.text) { _, _ in
                            proxy.scrollTo("end", anchor: .bottom)
                        }
                        .onAppear { proxy.scrollTo("end", anchor: .bottom) }
                    }
                }
                if screen.truncated {
                    Text("Cut at the host's size cap.").font(.caption2).foregroundStyle(.secondary)
                }
            } else {
                VStack {
                    Spacer()
                    Text("No screen yet: the pane is not running, or has not been read.")
                        .foregroundStyle(.secondary)
                    Spacer()
                }
                .frame(maxWidth: .infinity)
            }
        }
        .task(id: ref) {
            // The watch is held for as long as this view is on screen:
            // the task is cancelled when it leaves, and the release
            // runs after that.
            await model.watch(ref)
            while !Task.isCancelled {
                try? await Task.sleep(nanoseconds: 1_000_000_000)
            }
            await model.unwatch(ref)
        }
    }
}
