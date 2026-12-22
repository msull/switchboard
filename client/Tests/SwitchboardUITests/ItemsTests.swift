import Foundation
import SwitchboardProtocol
import XCTest

@testable import SwitchboardUI

/// A standing agent's items: the host's reply read, the board's groups,
/// and the line an answer is typed as.
final class ItemsTests: XCTestCase {
    func testTheHostsItemsReadAndGroupAsTheBoardShowsThem() throws {
        let json = #"""
        {"agent":"relay","version":7,"items":[
          {"key":"D5","state":"needs_answer","title":"File the bug?","body":"It **fails** on a cold start.",
           "options":[{"word":"file","consequence":"Opens an issue","recommended":true},{"word":"no"}],
           "history":[{"at_ms":1000,"kind":"asked","text":"File the bug?"}],"opened_ms":1000},
          {"key":"D6","state":"needs_answer","title":"Merge it?","options":[{"word":"merge"},{"word":"hold"}],
           "answer":{"words":"merge","by":"tapped","at_ms":2000},"opened_ms":1500},
          {"key":"T1","state":"owner_todo","title":"Rotate the key","opened_ms":1600},
          {"key":"W2","state":"waiting","title":"The nightly run","waits_on":{"due_ms":9000,"next":"read the log"},"opened_ms":1700},
          {"key":"W3","state":"waiting","title":"A ticket","due":true,
           "waits_on":{"next":"report","ticket":{"ticket":"t-12","what":"done","fired":"t-12 is done"}},"opened_ms":1800},
          {"key":"D1","state":"done","title":"Old","opened_ms":10,"closed_ms":20},
          {"key":"D2","state":"dropped","title":"Older","opened_ms":10,"closed_ms":20}
        ]}
        """#
        let body = try JSONDecoder().decode(StandingItemsBody.self, from: Data(json.utf8))
        XCTAssertEqual(body.agent, "relay")
        XCTAssertEqual(body.items.count, 7)
        XCTAssertEqual(body.items[0].options.first, ItemOptionView(word: "file", consequence: "Opens an issue", recommended: true))
        XCTAssertEqual(body.items[3].waitsOn?.dueMs, 9000)
        let board = ItemBoard(body.items)
        XCTAssertEqual(board.needsYou.map(\.key), ["D5", "T1"])
        XCTAssertEqual(board.answered.map(\.key), ["D6"], "answered and not yet carried out")
        XCTAssertEqual(board.waiting.map(\.key), ["W3", "W2"], "the due one first")
        XCTAssertEqual(board.closed, 2)
        // A to-do with no options of its own is answered with `done`.
        XCTAssertEqual(ItemBoard.words(for: body.items[2]).map(\.word), ["done"])
        XCTAssertEqual(ItemBoard.words(for: body.items[3]).map(\.word), [])
    }

    func testADueTimeThatFiredEndsTheTicketWaitShown() throws {
        let json = #"""
        {"next":"report","due_ms":9000,"due_fired_ms":9001,"ticket":{"ticket":"t-12","what":"decision"}}
        """#
        let wait = try JSONDecoder().decode(ItemWaitView.self, from: Data(json.utf8))
        XCTAssertNotNil(wait.ticket)
        XCTAssertNil(wait.shownTicket)
    }

    func testAReplyTheHostFittedSaysWhatItLeftOut() throws {
        let json = #"""
        {"agent":"relay","version":7,"closed_left_out":40,"items":[
          {"key":"D5","state":"owner_todo","title":"Read it","body":"It f","detail":"","opened_ms":1000,
           "history_left_out":3,"detail_shortened":16000,"body_shortened":12},
          {"key":"D6","state":"owner_todo","title":"Whole","opened_ms":1000},
          {"key":"D1","state":"done","title":"Old","opened_ms":10,"closed_ms":20}
        ]}
        """#
        let body = try JSONDecoder().decode(StandingItemsBody.self, from: Data(json.utf8))
        XCTAssertEqual(body.closedLeftOut, 40)
        XCTAssertEqual(body.items[0].historyLeftOut, 3)
        XCTAssertEqual(body.items[0].detailShortened, 16000)
        XCTAssertEqual(body.items[0].bodyShortened, 12)
        XCTAssertEqual(body.items[1].historyLeftOut, 0)
        XCTAssertEqual(body.items[1].detailShortened, 0)
        XCTAssertEqual(body.items[1].bodyShortened, 0)
        XCTAssertEqual(ItemBoard(body.items, closedLeftOut: body.closedLeftOut ?? 0).closed, 41)

        let whole = try JSONDecoder().decode(StandingItemsBody.self, from: Data(#"{"agent":"relay","items":[]}"#.utf8))
        XCTAssertNil(whole.closedLeftOut)
    }

    func testChosenAnswersAreTypedAsOneLineInTheBoardsOrder() {
        let board = ItemBoard([
            ItemView(key: "D5", state: "needs_answer", title: "a", options: [ItemOptionView(word: "file"), ItemOptionView(word: "no")]),
            ItemView(key: "D6", state: "needs_answer", title: "b", options: [ItemOptionView(word: "merge")],
                     answer: ItemAnswerView(words: "merge")),
            ItemView(key: "T1", state: "owner_todo", title: "c"),
        ])
        XCTAssertEqual(board.typed(["T1": "done", "D5": "file"]), "d5 file, t1 done")
        XCTAssertEqual(board.typed(["D5": "maybe"]), "", "a word the item does not offer is never typed")
        XCTAssertEqual(board.typed(["D6": "merge"]), "", "an item already answered is not answered again")
        XCTAssertEqual(board.typed([:]), "")
    }

    func testOnlyASessionInAStandingDirectoryIsAStandingAgent() {
        XCTAssertEqual(ItemBoard.agent(cwd: "/Users/me/Library/Application Support/Switchboard/standing/Relay"), "relay")
        XCTAssertEqual(ItemBoard.agent(cwd: "/data/standing/ops/"), "ops")
        XCTAssertNil(ItemBoard.agent(cwd: "/Users/me/code/standing-desk"))
        XCTAssertNil(ItemBoard.agent(cwd: "/Users/me/standing/ops/src"))
        XCTAssertNil(ItemBoard.agent(cwd: "standing"))
    }
}
