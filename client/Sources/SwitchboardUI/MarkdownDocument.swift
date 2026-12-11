import Foundation
import SwiftUI

/// One block of a Markdown file. The text of a block is Markdown source
/// still: its inline marks are read when it is drawn.
public enum MarkdownBlock: Equatable, Sendable {
    case heading(level: Int, text: String)
    case paragraph(String)
    /// One list item, `depth` levels in.
    case item(mark: ListMark, depth: Int, text: String)
    case code(language: String, text: String)
    case quote(String)
    case rule
    case table(MarkdownTable)

    public enum ListMark: Equatable, Sendable {
        case bullet
        /// The number as written, with its dot.
        case number(String)
        case task(done: Bool)
    }
}

/// A block and the line of the file it starts on, counted from 1, so a
/// link that names a line can be scrolled to.
public struct PlacedBlock: Equatable, Sendable {
    public let block: MarkdownBlock
    public let line: Int
}

/// A Markdown file cut into blocks: headings, paragraphs, list items,
/// fenced code, quotes, rules and pipe tables. It reads what agents and
/// people write in notes and plans, not every corner of the syntax: a
/// construct it does not know is a paragraph, never lost. Pure, so the
/// Mac tests cover it.
public enum MarkdownDocument {
    public static func blocks(_ text: String) -> [PlacedBlock] {
        let lines = text.replacingOccurrences(of: "\r\n", with: "\n")
            .split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var out: [PlacedBlock] = []
        var paragraph: [String] = []
        var paragraphLine = 0
        var i = 0

        func flush() {
            guard !paragraph.isEmpty else { return }
            out.append(PlacedBlock(block: .paragraph(joined(paragraph)), line: paragraphLine))
            paragraph = []
        }

        while i < lines.count {
            let line = lines[i]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            // Front matter: a `---` on the first line opens it.
            if i == 0, trimmed == "---", let close = lines.dropFirst().firstIndex(of: "---") {
                let body = lines[1..<close].joined(separator: "\n")
                out.append(PlacedBlock(block: .code(language: "yaml", text: body), line: 1))
                i = close + 1
                continue
            }
            if trimmed.isEmpty {
                flush()
                i += 1
                continue
            }
            if let fence = fence(trimmed) {
                flush()
                var body: [String] = []
                var j = i + 1
                while j < lines.count, !closes(lines[j], fence.mark) {
                    body.append(lines[j])
                    j += 1
                }
                out.append(PlacedBlock(
                    block: .code(language: fence.language, text: body.joined(separator: "\n")), line: i + 1))
                i = min(j + 1, lines.count)
                continue
            }
            if let heading = heading(trimmed) {
                flush()
                out.append(PlacedBlock(block: heading, line: i + 1))
                i += 1
                continue
            }
            // A line of `=` or `-` under a paragraph makes it a heading.
            if !paragraph.isEmpty, let level = underline(trimmed) {
                out.append(PlacedBlock(
                    block: .heading(level: level, text: joined(paragraph)), line: paragraphLine))
                paragraph = []
                i += 1
                continue
            }
            if isRule(trimmed) {
                flush()
                out.append(PlacedBlock(block: .rule, line: i + 1))
                i += 1
                continue
            }
            if i + 1 < lines.count, line.contains("|"), let alignments = MarkdownTable.delimiter(lines[i + 1]) {
                let header = MarkdownTable.cells(line)
                if header.count == alignments.count {
                    flush()
                    var rows: [[String]] = []
                    var j = i + 2
                    while j < lines.count, lines[j].contains("|"),
                        !lines[j].trimmingCharacters(in: .whitespaces).isEmpty
                    {
                        rows.append(MarkdownTable.cells(lines[j]))
                        j += 1
                    }
                    out.append(PlacedBlock(
                        block: .table(MarkdownTable(header: header, alignments: alignments, rows: rows)),
                        line: i + 1))
                    i = j
                    continue
                }
            }
            if trimmed.hasPrefix(">") {
                flush()
                var body: [String] = []
                var j = i
                while j < lines.count {
                    let t = lines[j].trimmingCharacters(in: .whitespaces)
                    guard t.hasPrefix(">") else { break }
                    body.append(String(t.dropFirst()).trimmingCharacters(in: .whitespaces))
                    j += 1
                }
                out.append(PlacedBlock(block: .quote(body.joined(separator: "\n")), line: i + 1))
                i = j
                continue
            }
            if let item = item(line) {
                flush()
                var text = [item.text]
                var j = i + 1
                // Lines set in under the item, that start nothing of
                // their own, go on with it.
                while j < lines.count {
                    let next = lines[j]
                    let t = next.trimmingCharacters(in: .whitespaces)
                    guard !t.isEmpty, indent(next) >= 2, Self.item(next) == nil, fence(t) == nil else { break }
                    text.append(t)
                    j += 1
                }
                out.append(PlacedBlock(
                    block: .item(mark: item.mark, depth: item.depth, text: joined(text)), line: i + 1))
                i = j
                continue
            }
            if paragraph.isEmpty { paragraphLine = i + 1 }
            paragraph.append(line)
            i += 1
        }
        flush()
        return out
    }

    /// The block a line of the file is in: the last one that starts at
    /// or before it.
    public static func index(ofLine line: Int, in blocks: [PlacedBlock]) -> Int? {
        blocks.lastIndex { $0.line <= line } ?? (blocks.isEmpty ? nil : 0)
    }

    /// Lines of one paragraph as one text: a line break in the source is
    /// a space, unless the line ends in two spaces or a backslash.
    static func joined(_ lines: [String]) -> String {
        var out = ""
        for (n, line) in lines.enumerated() {
            let hard = line.hasSuffix("  ") || line.hasSuffix("\\")
            var text = line.trimmingCharacters(in: .whitespaces)
            if text.hasSuffix("\\") { text.removeLast() }
            out += text
            if n + 1 < lines.count { out += hard ? "\n" : " " }
        }
        return out
    }

    static func fence(_ trimmed: String) -> (mark: String, language: String)? {
        for mark in ["```", "~~~"] where trimmed.hasPrefix(mark) {
            let rest = trimmed.drop { $0 == mark.first }
            return (mark, rest.trimmingCharacters(in: .whitespaces))
        }
        return nil
    }

    static func closes(_ line: String, _ mark: String) -> Bool {
        let t = line.trimmingCharacters(in: .whitespaces)
        return t.hasPrefix(mark) && t.allSatisfy { $0 == mark.first }
    }

    static func heading(_ trimmed: String) -> MarkdownBlock? {
        let hashes = trimmed.prefix { $0 == "#" }.count
        guard (1...6).contains(hashes) else { return nil }
        let rest = trimmed.dropFirst(hashes)
        guard rest.isEmpty || rest.first == " " else { return nil }
        var text = rest.trimmingCharacters(in: .whitespaces)
        // Closing hashes are decoration.
        if let last = text.lastIndex(where: { $0 != "#" }), text.hasSuffix("#"),
            text[last] == " "
        {
            text = String(text[...last]).trimmingCharacters(in: .whitespaces)
        }
        return .heading(level: hashes, text: text)
    }

    static func underline(_ trimmed: String) -> Int? {
        guard trimmed.count >= 2 else { return nil }
        if trimmed.allSatisfy({ $0 == "=" }) { return 1 }
        if trimmed.allSatisfy({ $0 == "-" }) { return 2 }
        return nil
    }

    static func isRule(_ trimmed: String) -> Bool {
        let marks = trimmed.filter { $0 != " " }
        guard marks.count >= 3, let first = marks.first, "-*_".contains(first) else { return false }
        return marks.allSatisfy { $0 == first }
    }

    static func indent(_ line: String) -> Int {
        var n = 0
        for ch in line {
            if ch == " " { n += 1 } else if ch == "\t" { n += 4 } else { break }
        }
        return n
    }

    static func item(_ line: String) -> (mark: MarkdownBlock.ListMark, depth: Int, text: String)? {
        let depth = min(indent(line) / 2, 6)
        let t = line.trimmingCharacters(in: .whitespaces)
        var mark: MarkdownBlock.ListMark
        var rest: Substring
        if let first = t.first, "-*+".contains(first), t.dropFirst().first == " " {
            mark = .bullet
            rest = t.dropFirst(2)
        } else {
            let digits = t.prefix { $0.isNumber }
            let after = t.dropFirst(digits.count)
            guard !digits.isEmpty, digits.count <= 9, let dot = after.first, ".)".contains(dot),
                after.dropFirst().first == " "
            else { return nil }
            mark = .number("\(digits).")
            rest = after.dropFirst(2)
        }
        var text = rest.trimmingCharacters(in: .whitespaces)
        if case .bullet = mark {
            for (box, done) in [("[ ] ", false), ("[x] ", true), ("[X] ", true)] where text.hasPrefix(box) {
                mark = .task(done: done)
                text = String(text.dropFirst(box.count))
            }
        }
        return (mark, depth, text)
    }
}

/// A Markdown file drawn as a document: headings sized, lists set in,
/// code in its own face on a ground, quotes barred, tables as grids.
/// Blocks are made as they scroll into view, and a line a link named is
/// scrolled to.
struct MarkdownDocumentView: View {
    let text: String
    /// The line to bring into view, and a count that moves when it is
    /// asked for again.
    var line: Int?
    var asked: Int = 0
    @State private var blocks: [PlacedBlock] = []
    @Environment(\.textScale) private var scale

    var body: some View {
        ScrollViewReader { proxy in
            ScrollView(.vertical) {
                LazyVStack(alignment: .leading, spacing: 10) {
                    ForEach(Array(blocks.enumerated()), id: \.offset) { index, placed in
                        view(placed.block)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .id(index)
                    }
                }
                .padding(.vertical, 4)
            }
            .onChange(of: text, initial: true) { _, new in
                blocks = MarkdownDocument.blocks(new)
            }
            .onChange(of: asked, initial: true) { _, _ in
                guard let line, let index = MarkdownDocument.index(ofLine: line, in: MarkdownDocument.blocks(text))
                else { return }
                withAnimation { proxy.scrollTo(index, anchor: .top) }
            }
        }
    }

    private func size(_ factor: Double) -> CGFloat { ScreenScale.prosePoints * scale * factor }

    @ViewBuilder
    private func view(_ block: MarkdownBlock) -> some View {
        switch block {
        case .heading(let level, let text):
            let factor: Double = [1: 1.7, 2: 1.4, 3: 1.2][level] ?? 1.05
            Text(AgentText.inline(text))
                .font(.system(size: size(factor), weight: .bold))
                .padding(.top, level <= 2 ? 8 : 4)
                .textSelection(.enabled)
        case .paragraph(let text):
            Text(AgentText.inline(text))
                .font(Scaled.prose(scale))
                .textSelection(.enabled)
        case .item(let mark, let depth, let text):
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Self.marker(mark)
                    .font(Scaled.prose(scale))
                    .foregroundStyle(.secondary)
                    .frame(minWidth: 18, alignment: .trailing)
                Text(AgentText.inline(text))
                    .font(Scaled.prose(scale))
                    .textSelection(.enabled)
            }
            .padding(.leading, CGFloat(depth) * 20)
            // Items of one list sit closer than blocks do.
            .padding(.vertical, -3)
        case .code(let language, let text):
            VStack(alignment: .leading, spacing: 4) {
                if !language.isEmpty {
                    Text(language).font(.caption2).foregroundStyle(.secondary)
                }
                ScrollView(.horizontal, showsIndicators: false) {
                    Text(text.isEmpty ? " " : text)
                        .font(.system(size: size(0.85), design: .monospaced))
                        .textSelection(.enabled)
                        .fixedSize(horizontal: true, vertical: true)
                }
            }
            .padding(10)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 8))
        case .quote(let text):
            HStack(alignment: .top, spacing: 10) {
                RoundedRectangle(cornerRadius: 1.5).fill(.secondary).frame(width: 3)
                Text(AgentText.inline(text))
                    .font(Scaled.prose(scale))
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            }
            .fixedSize(horizontal: false, vertical: true)
        case .rule:
            Divider().padding(.vertical, 4)
        case .table(let table):
            ScrollView(.horizontal, showsIndicators: false) {
                MarkdownTableView(table: table)
            }
        }
    }

    @ViewBuilder
    private static func marker(_ mark: MarkdownBlock.ListMark) -> some View {
        switch mark {
        case .bullet: Text("•")
        case .number(let n): Text(n).monospacedDigit()
        case .task(let done): Image(systemName: done ? "checkmark.square.fill" : "square")
        }
    }
}
