import Foundation

/// `GET standing/{name}/items`: a standing agent's items as its card on
/// the Mac shows them, every string masked by the host.
public struct StandingItemsBody: Decodable, Sendable, Equatable {
    public let agent: String
    public let items: [ItemView]
    /// Closed items the host left out to fit the reply, the oldest first.
    public let closedLeftOut: Int?

    public init(agent: String, items: [ItemView], closedLeftOut: Int? = nil) {
        self.agent = agent
        self.items = items
        self.closedLeftOut = closedLeftOut
    }

    enum CodingKeys: String, CodingKey {
        case agent, items
        case closedLeftOut = "closed_left_out"
    }
}

/// One option of a question: the word the owner answers with and what
/// choosing it does.
public struct ItemOptionView: Decodable, Sendable, Equatable, Hashable {
    public let word: String
    public let consequence: String
    public let recommended: Bool

    public init(word: String, consequence: String = "", recommended: Bool = false) {
        self.word = word
        self.consequence = consequence
        self.recommended = recommended
    }

    enum CodingKeys: String, CodingKey {
        case word, consequence, recommended
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        word = try c.decode(String.self, forKey: .word)
        consequence = try c.decodeIfPresent(String.self, forKey: .consequence) ?? ""
        recommended = try c.decodeIfPresent(Bool.self, forKey: .recommended) ?? false
    }
}

/// What an item waits on: a time, an event or a Dispatch ticket, and
/// what the agent does next.
public struct ItemWaitView: Decodable, Sendable, Equatable {
    public let dueMs: UInt64?
    public let event: String?
    public let next: String
    public let ticket: ItemTicketWaitView?
    /// When the due time fired, which ends the ticket wait too.
    public let dueFiredMs: UInt64?

    /// The ticket wait to show: none once the due time ended it.
    public var shownTicket: ItemTicketWaitView? { dueFiredMs == nil ? ticket : nil }

    public init(
        dueMs: UInt64? = nil, event: String? = nil, next: String, ticket: ItemTicketWaitView? = nil,
        dueFiredMs: UInt64? = nil
    ) {
        self.dueMs = dueMs
        self.event = event
        self.next = next
        self.ticket = ticket
        self.dueFiredMs = dueFiredMs
    }

    enum CodingKeys: String, CodingKey {
        case dueMs = "due_ms"
        case dueFiredMs = "due_fired_ms"
        case event, next, ticket
    }
}

public struct ItemTicketWaitView: Decodable, Sendable, Equatable {
    public let ticket: String
    public let host: String?
    /// `decision`, `stage`, `done` or `failed`.
    public let what: String
    /// The line the wait fired with, once it fired.
    public let fired: String?

    public init(ticket: String, host: String? = nil, what: String, fired: String? = nil) {
        self.ticket = ticket
        self.host = host
        self.what = what
        self.fired = fired
    }
}

/// An answer recorded and not yet carried out.
public struct ItemAnswerView: Decodable, Sendable, Equatable {
    public let words: String
    /// `typed` or `tapped`.
    public let by: String

    public init(words: String, by: String = "typed") {
        self.words = words
        self.by = by
    }
}

public struct ItemHistoryView: Decodable, Sendable, Equatable {
    public let atMs: UInt64
    /// `asked`, `answered`, `changed`, `carried_out` or `note`.
    public let kind: String
    public let text: String

    enum CodingKeys: String, CodingKey {
        case atMs = "at_ms"
        case kind, text
    }
}

/// One item of a standing agent's.
public struct ItemView: Decodable, Sendable, Equatable, Identifiable {
    public let key: String
    /// `needs_answer`, `owner_todo`, `waiting`, `done` or `dropped`.
    public let state: String
    public let title: String
    public let body: String
    public let options: [ItemOptionView]
    public let waitsOn: ItemWaitView?
    /// A waiting item whose due time has passed.
    public let due: Bool
    public let answer: ItemAnswerView?
    public let history: [ItemHistoryView]
    public let links: [String]
    public let openedMs: UInt64
    public let closedMs: UInt64?
    public let detail: String
    /// What this reply left out of an open item to fit, which the Mac
    /// still has: history lines, and characters of the detail and body.
    public let historyLeftOut: Int
    public let detailShortened: Int
    public let bodyShortened: Int

    public var id: String { key }

    public init(
        key: String, state: String, title: String, body: String = "", options: [ItemOptionView] = [],
        waitsOn: ItemWaitView? = nil, due: Bool = false, answer: ItemAnswerView? = nil,
        history: [ItemHistoryView] = [], links: [String] = [], openedMs: UInt64 = 0, closedMs: UInt64? = nil,
        detail: String = "", historyLeftOut: Int = 0, detailShortened: Int = 0, bodyShortened: Int = 0
    ) {
        self.key = key
        self.state = state
        self.title = title
        self.body = body
        self.options = options
        self.waitsOn = waitsOn
        self.due = due
        self.answer = answer
        self.history = history
        self.links = links
        self.openedMs = openedMs
        self.closedMs = closedMs
        self.detail = detail
        self.historyLeftOut = historyLeftOut
        self.detailShortened = detailShortened
        self.bodyShortened = bodyShortened
    }

    enum CodingKeys: String, CodingKey {
        case key, state, title, body, options
        case waitsOn = "waits_on"
        case due, answer, history, links
        case openedMs = "opened_ms"
        case closedMs = "closed_ms"
        case detail
        case historyLeftOut = "history_left_out"
        case detailShortened = "detail_shortened"
        case bodyShortened = "body_shortened"
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = try c.decode(String.self, forKey: .key)
        state = try c.decode(String.self, forKey: .state)
        title = try c.decode(String.self, forKey: .title)
        body = try c.decodeIfPresent(String.self, forKey: .body) ?? ""
        options = try c.decodeIfPresent([ItemOptionView].self, forKey: .options) ?? []
        waitsOn = try c.decodeIfPresent(ItemWaitView.self, forKey: .waitsOn)
        due = try c.decodeIfPresent(Bool.self, forKey: .due) ?? false
        answer = try c.decodeIfPresent(ItemAnswerView.self, forKey: .answer)
        history = try c.decodeIfPresent([ItemHistoryView].self, forKey: .history) ?? []
        links = try c.decodeIfPresent([String].self, forKey: .links) ?? []
        openedMs = try c.decodeIfPresent(UInt64.self, forKey: .openedMs) ?? 0
        closedMs = try c.decodeIfPresent(UInt64.self, forKey: .closedMs)
        detail = try c.decodeIfPresent(String.self, forKey: .detail) ?? ""
        historyLeftOut = try c.decodeIfPresent(Int.self, forKey: .historyLeftOut) ?? 0
        detailShortened = try c.decodeIfPresent(Int.self, forKey: .detailShortened) ?? 0
        bodyShortened = try c.decodeIfPresent(Int.self, forKey: .bodyShortened) ?? 0
    }
}

/// A standing agent's items as its board groups them, and the line an
/// answer is typed as. Pure, so it is tested.
public struct ItemBoard: Equatable, Sendable {
    /// Questions with no answer yet, and the owner's to-dos.
    public var needsYou: [ItemView] = []
    /// Answered and not yet carried out.
    public var answered: [ItemView] = []
    /// Waiting on a time, an event or a ticket, the due ones first.
    public var waiting: [ItemView] = []
    /// Done or dropped, those the host left out of the reply included.
    public var closed = 0

    /// The word a to-do is answered with: the owner did it.
    public static let doneWord = "done"

    public init(_ items: [ItemView], closedLeftOut: Int = 0) {
        closed = closedLeftOut
        for item in items {
            switch item.state {
            case "needs_answer", "owner_todo":
                if item.answer == nil { needsYou.append(item) } else { answered.append(item) }
            case "waiting":
                waiting.append(item)
            default:
                closed += 1
            }
        }
        // A stable sort: the host's order within the due and the rest.
        waiting = waiting.filter(\.due) + waiting.filter { !$0.due }
    }

    /// The words an item is answered with: its options', or `done` for
    /// a to-do that names none.
    public static func words(for item: ItemView) -> [ItemOptionView] {
        if !item.options.isEmpty { return item.options }
        return item.state == "owner_todo" ? [ItemOptionView(word: doneWord)] : []
    }

    /// The line that answers the chosen items, as the owner would type
    /// it and as the Mac's board types it: `d5 file, d6 no`, in the
    /// board's order. Only an item still waiting on an answer, with a
    /// word it offers, is in it.
    public func typed(_ chosen: [String: String]) -> String {
        needsYou.compactMap { item -> String? in
            guard let word = chosen[item.key], Self.words(for: item).contains(where: { $0.word == word })
            else { return nil }
            return "\(item.key.lowercased()) \(word)"
        }
        .joined(separator: ", ")
    }

    /// The name a standing agent's items are kept under, read from where
    /// its session runs: a standing agent's directory is
    /// `<data dir>/standing/<name>`, and no other session's is.
    public static func agent(cwd: String) -> String? {
        let parts = cwd.split(separator: "/")
        guard parts.count >= 2, parts[parts.count - 2] == "standing" else { return nil }
        return parts[parts.count - 1].lowercased()
    }
}
