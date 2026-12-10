import Foundation
import XCTest

@testable import SwitchboardUI

/// A Markdown file cut into the blocks its view draws.
final class MarkdownDocumentTests: XCTestCase {
    private func blocks(_ text: String) -> [MarkdownBlock] {
        MarkdownDocument.blocks(text).map(\.block)
    }

    func testHeadingsParagraphsAndRulesAreBlocksOnTheirLines() {
        let text = "# Plan\n\nFirst line\nsecond line.  \nthird\n\n---\n## Next ##\nTitle\n=====\n#hashtag"
        let placed = MarkdownDocument.blocks(text)
        XCTAssertEqual(placed.map(\.block), [
            .heading(level: 1, text: "Plan"),
            .paragraph("First line second line.\nthird"),
            .rule,
            .heading(level: 2, text: "Next"),
            .heading(level: 1, text: "Title"),
            .paragraph("#hashtag"),
        ])
        XCTAssertEqual(placed.map(\.line), [1, 3, 7, 8, 9, 11])
        XCTAssertEqual(MarkdownDocument.index(ofLine: 4, in: placed), 1, "a line inside a paragraph is that paragraph")
        XCTAssertEqual(MarkdownDocument.index(ofLine: 99, in: placed), 5)
        XCTAssertNil(MarkdownDocument.index(ofLine: 1, in: []))
    }

    func testListsKeepTheirMarksDepthAndContinuedLines() {
        let text = "- one\n  goes on\n  - nested\n* [ ] to do\n* [x] done\n1. first\n2) second\n-not a list\n* * *"
        XCTAssertEqual(blocks(text), [
            .item(mark: .bullet, depth: 0, text: "one goes on"),
            .item(mark: .bullet, depth: 1, text: "nested"),
            .item(mark: .task(done: false), depth: 0, text: "to do"),
            .item(mark: .task(done: true), depth: 0, text: "done"),
            .item(mark: .number("1."), depth: 0, text: "first"),
            .item(mark: .number("2."), depth: 0, text: "second"),
            .paragraph("-not a list"),
            .rule,
        ])
    }

    func testCodeQuotesTablesAndFrontMatter() {
        let text = """
            ---
            name: x
            ---
            > quoted
            > more

            ```swift
            # not a heading
            - not a list
            ```
            | a | b |
            |---|--:|
            | 1 | 2 |
            ~~~
            unclosed
            """
        XCTAssertEqual(blocks(text), [
            .code(language: "yaml", text: "name: x"),
            .quote("quoted\nmore"),
            .code(language: "swift", text: "# not a heading\n- not a list"),
            .table(MarkdownTable(header: ["a", "b"], alignments: [.leading, .trailing], rows: [["1", "2"]])),
            .code(language: "", text: "unclosed"),
        ])
        XCTAssertEqual(blocks(""), [])
        XCTAssertEqual(blocks("a | b\nno table"), [.paragraph("a | b no table")])
    }
}
