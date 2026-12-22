import SwiftUI
import SwitchboardClientCore
import SwitchboardProtocol
import SwitchboardTransport

/// How long the items pane waits between reads while it is open.
private let itemsPoll: Duration = .seconds(4)

/// A standing agent's items beside its card, as its card on the Mac
/// groups them: what needs the owner, what is answered and not yet
/// carried out, and what waits. An option tapped is only chosen; Send
/// types the chosen answers into the agent's session as one line, the
/// line the owner would type themselves.
struct ItemsPane: View {
    @Bindable var model: BrowserModel
    /// The standing agent's session, which answers are sent to.
    let owner: SessionRef
    /// The name its items are kept under.
    let agent: String
    /// Empties the pane it is in, back to that pane's chooser.
    let close: () -> Void
    @State private var read: StandingItemsBody?
    @State private var failure: String?
    /// The option chosen for each item, by its key, until sent.
    @State private var chosen: [String: String] = [:]
    /// The items whose detail and history are open.
    @State private var open: Set<String> = []
    @State private var busy = false
    @State private var note: String?

    private var board: ItemBoard { ItemBoard(read?.items ?? [], closedLeftOut: read?.closedLeftOut ?? 0) }

    var body: some View {
        let board = board
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Label("Items", systemImage: "checklist").font(.headline)
                Text(agent).font(.caption).foregroundStyle(.secondary)
                Spacer()
                Button(action: close) {
                    Image(systemName: "xmark").font(.caption)
                }
                .buttonStyle(.bordered)
                .buttonBorderShape(.circle)
                .controlSize(.mini)
                .accessibilityLabel("Empty the pane")
                .help("Put something else in this pane")
            }
            if read != nil {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 8) {
                        section("Needs you", board.needsYou, empty: "Nothing needs you.")
                        if !board.answered.isEmpty { section("Answered", board.answered) }
                        if !board.waiting.isEmpty { section("Waiting", board.waiting) }
                        if board.closed > 0 {
                            Text("\(board.closed) closed").font(.caption).foregroundStyle(.secondary)
                                .padding(.top, 4)
                        }
                    }
                }
                sendRow(board)
            } else if let failure {
                Text(failure).font(.callout).foregroundStyle(.secondary)
                Spacer(minLength: 0)
            } else {
                ProgressView().frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .padding()
        .task(id: owner) {
            while !Task.isCancelled {
                await load()
                try? await Task.sleep(for: itemsPoll)
            }
        }
    }

    private func load() async {
        do {
            let body = try await model.readStandingItems(on: owner.serverID, agent)
            if body != read { read = body }
            failure = nil
            // A choice for an item that no longer waits on an answer is dropped.
            let waiting = Set(ItemBoard(body.items).needsYou.map(\.key))
            chosen = chosen.filter { waiting.contains($0.key) }
        } catch RemoteError.refused(_, "not_found", _) {
            if read == nil {
                failure = "This host has no items for \(agent): it needs a newer Switchboard, or this is not a standing agent."
            }
        } catch RemoteError.refused(_, _, let message) {
            if read == nil { failure = message }
        } catch {
            // Offline or busy: what is held stays, and the next read retries.
            if read == nil { failure = "The host did not answer." }
        }
    }

    @ViewBuilder
    private func section(_ title: String, _ items: [ItemView], empty: String? = nil) -> some View {
        Text(title).font(.subheadline.bold()).padding(.top, 4)
        if items.isEmpty, let empty {
            Text(empty).font(.callout).foregroundStyle(.secondary)
        }
        ForEach(items) { item in
            row(item)
        }
    }

    private func row(_ item: ItemView) -> some View {
        let isOpen = open.contains(item.key)
        return VStack(alignment: .leading, spacing: 6) {
            Button {
                if isOpen { open.remove(item.key) } else { open.insert(item.key) }
            } label: {
                HStack(alignment: .firstTextBaseline, spacing: 6) {
                    Text(item.key).font(.caption.monospaced().bold()).foregroundStyle(.secondary)
                    Text(item.title).font(.callout.bold()).multilineTextAlignment(.leading)
                    Spacer(minLength: 0)
                    Image(systemName: isOpen ? "chevron.up" : "chevron.down")
                        .font(.caption2).foregroundStyle(.secondary)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityHint(isOpen ? "Hide the detail" : "Show the detail and history")
            if !item.body.isEmpty {
                Text(AgentText.inline(item.body))
                    .font(.callout)
                    .lineLimit(isOpen ? nil : 4)
                    .textSelection(.enabled)
            }
            if item.bodyShortened > 0 { shortened }
            if let answer = item.answer {
                Label("Answered: \(answer.words)", systemImage: "checkmark.circle")
                    .font(.callout).foregroundStyle(.green)
            } else {
                options(item)
            }
            if let wait = item.waitsOn {
                waitLine(item, wait)
            }
            if isOpen { detail(item) }
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.quaternary.opacity(0.5), in: RoundedRectangle(cornerRadius: 10))
    }

    /// The words an item is answered with, each with what it does; a
    /// tap chooses one, and a second tap lets it go.
    @ViewBuilder
    private func options(_ item: ItemView) -> some View {
        let words = ItemBoard.words(for: item)
        if item.state != "waiting", !words.isEmpty {
            VStack(alignment: .leading, spacing: 4) {
                ForEach(words, id: \.word) { option in
                    let on = chosen[item.key] == option.word
                    Button {
                        chosen[item.key] = on ? nil : option.word
                    } label: {
                        HStack(alignment: .firstTextBaseline, spacing: 6) {
                            Image(systemName: on ? "largecircle.fill.circle" : "circle").font(.caption)
                            VStack(alignment: .leading, spacing: 1) {
                                HStack(spacing: 4) {
                                    Text(option.word).font(.callout.bold())
                                    if option.recommended {
                                        Text("recommended").font(.caption2).foregroundStyle(.secondary)
                                    }
                                }
                                if !option.consequence.isEmpty {
                                    Text(option.consequence).font(.caption).foregroundStyle(.secondary)
                                        .multilineTextAlignment(.leading)
                                }
                            }
                            Spacer(minLength: 0)
                        }
                    }
                    .buttonStyle(.bordered)
                    .tint(on ? .accentColor : nil)
                    .accessibilityLabel("\(item.key) \(option.word)")
                }
            }
        }
    }

    private func waitLine(_ item: ItemView, _ wait: ItemWaitView) -> some View {
        var parts: [String] = []
        if let ticket = wait.shownTicket {
            parts.append(ticket.fired ?? "ticket \(ticket.ticket), on \(ticket.what)")
        }
        if let event = wait.event, !event.isEmpty { parts.append(event) }
        if let due = wait.dueMs, let at = clock(due) { parts.append(item.due ? "due since \(at)" : "at \(at)") }
        if !wait.next.isEmpty { parts.append("then \(wait.next)") }
        return Label(parts.joined(separator: " · "), systemImage: item.due ? "alarm" : "hourglass")
            .font(.caption)
            .foregroundStyle(item.due ? Color.orange : Color.secondary)
    }

    /// Said under a text, or above a history, the host cut to fit.
    private var shortened: some View {
        Text("Shortened for this reply; the Mac has it all.").font(.caption2).foregroundStyle(.secondary)
    }

    @ViewBuilder
    private func detail(_ item: ItemView) -> some View {
        if !item.detail.isEmpty {
            Text(AgentText.inline(item.detail)).font(.caption).textSelection(.enabled)
        }
        if item.detailShortened > 0 { shortened }
        ForEach(item.links, id: \.self) { link in
            if let url = URL(string: link), url.scheme != nil {
                Link(link, destination: url).font(.caption).lineLimit(1).truncationMode(.middle)
            } else {
                Text(link).font(.caption.monospaced())
            }
        }
        if item.historyLeftOut > 0 { shortened }
        ForEach(Array(item.history.enumerated()), id: \.offset) { _, line in
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(clock(line.atMs) ?? "").font(.caption2.monospacedDigit()).foregroundStyle(.secondary)
                Text(line.kind.replacingOccurrences(of: "_", with: " ")).font(.caption2.bold())
                Text(line.text).font(.caption2)
            }
        }
    }

    /// The Send row: the line that will be typed, shown before it is.
    @ViewBuilder
    private func sendRow(_ board: ItemBoard) -> some View {
        let line = board.typed(chosen)
        let control = model.scope(for: owner) == .control
        if !line.isEmpty || note != nil {
            VStack(alignment: .leading, spacing: 4) {
                if let note {
                    Text(note).font(.caption).foregroundStyle(.secondary)
                }
                if !line.isEmpty {
                    HStack {
                        Text(line).font(.callout.monospaced()).lineLimit(2)
                        Spacer(minLength: 4)
                        Button("Clear") { chosen = [:] }
                            .controlSize(.small)
                        Button("Send") { send(line) }
                            .buttonStyle(.borderedProminent)
                            .controlSize(.small)
                            .disabled(busy || !control)
                            .help(control ? "Type these answers into the agent's session" : "This device only reads this host")
                    }
                }
            }
        }
    }

    private func send(_ line: String) {
        busy = true
        note = nil
        Task {
            let outcome = await model.send(owner, text: line)
            if outcome == .accepted {
                chosen = [:]
                note = "Sent: \(line)"
            } else {
                note = outcome.note
            }
            busy = false
            await load()
        }
    }
}
