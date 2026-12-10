import Foundation
import SwitchboardClientCore
import SwitchboardProtocol
import XCTest

@testable import SwitchboardUI

/// The pin board: where tiles go, how they move, and that a board
/// survives a save.
final class BoardTests: XCTestCase {
    let a = ServerID("11111111-1111-1111-1111-111111111111")

    func testTheGridSharesTheBoardAmongTheColumnsAndAtMostTwoRows() {
        XCTAssertEqual(BoardLayout.rows(count: 0, columns: 3), 1)
        XCTAssertEqual(BoardLayout.rows(count: 3, columns: 3), 1)
        XCTAssertEqual(BoardLayout.rows(count: 4, columns: 3), 2)
        XCTAssertEqual(BoardLayout.rows(count: 7, columns: 3), 3)
        let size = CGSize(width: 1024, height: 500)
        let one = BoardLayout.tileSize(count: 2, columns: 3, in: size, spacing: 12)
        XCTAssertEqual(one.width, (1024 - 24) / 3, accuracy: 1e-9)
        XCTAssertEqual(one.height, 500, accuracy: 1e-9)
        let two = BoardLayout.tileSize(count: 7, columns: 3, in: size, spacing: 12)
        XCTAssertEqual(two.height, (500 - 12) / 2, accuracy: 1e-9, "a third row scrolls rather than shrinking the tiles")
        let origin = BoardLayout.origin(of: 4, columns: 3, tile: CGSize(width: 100, height: 50), spacing: 10)
        XCTAssertEqual(origin, CGPoint(x: 110, y: 60))
    }

    func testADraggedTileLandsInTheSlotUnderItsCentreAndTheOrderMoves() {
        let tile = CGSize(width: 100, height: 50)
        XCTAssertEqual(BoardLayout.slot(at: CGPoint(x: 150, y: 20), count: 6, columns: 3, tile: tile, spacing: 10), 1)
        XCTAssertEqual(BoardLayout.slot(at: CGPoint(x: 230, y: 80), count: 6, columns: 3, tile: tile, spacing: 10), 5)
        XCTAssertEqual(BoardLayout.slot(at: CGPoint(x: -40, y: -40), count: 6, columns: 3, tile: tile, spacing: 10), 0)
        XCTAssertEqual(BoardLayout.slot(at: CGPoint(x: 900, y: 900), count: 4, columns: 3, tile: tile, spacing: 10), 3, "never past the last tile")
        // Put down beside the tile under the finger: before it from its
        // left half, after it from its right.
        let left = BoardLayout.drop(at: CGPoint(x: 120, y: 20), count: 6, columns: 3, tile: tile, spacing: 10)
        XCTAssertEqual(left.slot, 1)
        XCTAssertFalse(left.after)
        let right = BoardLayout.drop(at: CGPoint(x: 190, y: 20), count: 6, columns: 3, tile: tile, spacing: 10)
        XCTAssertEqual(right.slot, 1)
        XCTAssertTrue(right.after)
        XCTAssertEqual(BoardLayout.landing(from: 0, slot: 2, after: false), 1)
        XCTAssertEqual(BoardLayout.landing(from: 0, slot: 2, after: true), 2)
        XCTAssertEqual(BoardLayout.landing(from: 4, slot: 2, after: false), 2)
        XCTAssertEqual(BoardLayout.landing(from: 4, slot: 2, after: true), 3)
        XCTAssertEqual(BoardLayout.landing(from: 2, slot: 2, after: false), 2, "beside itself is where it is")
        XCTAssertEqual(BoardLayout.landing(from: 2, slot: 2, after: true), 2)
        XCTAssertEqual(BoardLayout.landing(from: 2, slot: 1, after: true), 2, "after the one before it is where it is")
        XCTAssertEqual(BoardLayout.landing(from: 2, slot: 3, after: false), 2)
        XCTAssertEqual(BoardLayout.reordered(["a", "b", "c", "d"], from: 0, to: 2), ["b", "c", "a", "d"])
        XCTAssertEqual(BoardLayout.reordered(["a", "b", "c", "d"], from: 3, to: 1), ["a", "d", "b", "c"])
        XCTAssertEqual(BoardLayout.reordered(["a", "b"], from: 1, to: 1), ["a", "b"])
        XCTAssertEqual(BoardLayout.reordered(["a", "b"], from: 5, to: 0), ["a", "b"])
    }

    func testABoardRoundTripsThroughThePresentationStateAndAnOldStateHasNone() throws {
        var state = PresentationState()
        let ref = SessionRef(serverID: a, recordID: "r1")
        let file = FileRef(serverID: a, projectID: "p", path: "docs/plan.md")
        state.boards = [Board(name: "Client work", tiles: [
            BoardTile(item: .session(ref)),
            BoardTile(item: .file(file)),
        ], columns: 4)]
        let data = try JSONEncoder().encode(state)
        let back = try JSONDecoder().decode(PresentationState.self, from: data)
        XCTAssertEqual(back.boards, state.boards)
        // A board saved by the first build, with a frame per tile and no columns.
        let early = #"{"boards":[{"id":"22222222-2222-2222-2222-222222222222","name":"Old","created":0,"tiles":[{"id":"33333333-3333-3333-3333-333333333333","item":{"session":{"_0":{"serverID":"11111111-1111-1111-1111-111111111111","recordID":"r1"}}},"frame":{"x":0,"y":0,"w":0.3,"h":0.5}}]}]}"#
        let old = try JSONDecoder().decode(PresentationState.self, from: Data(early.utf8))
        XCTAssertEqual(old.boards.first?.columns, 3)
        XCTAssertEqual(old.boards.first?.tiles.first?.item, .session(ref))
        let none = try JSONDecoder().decode(PresentationState.self, from: Data(#"{"browse":"list"}"#.utf8))
        XCTAssertEqual(none.boards, [Board]())
    }

    func testACarouselTurnsOnASwipeFarOrFastEnoughAndStopsAtTheEnds() {
        // Carried a quarter of the page, or thrown to coast half of it.
        XCTAssertEqual(BoardLayout.page(after: 1, count: 3, translation: -260, predicted: -260, width: 1000), 2)
        XCTAssertEqual(BoardLayout.page(after: 1, count: 3, translation: 260, predicted: 260, width: 1000), 0)
        XCTAssertEqual(BoardLayout.page(after: 1, count: 3, translation: -80, predicted: -700, width: 1000), 2)
        XCTAssertEqual(BoardLayout.page(after: 1, count: 3, translation: -80, predicted: -120, width: 1000), 1, "a nudge stays put")
        XCTAssertEqual(BoardLayout.page(after: 2, count: 3, translation: -900, predicted: -900, width: 1000), 2, "nothing after the last")
        XCTAssertEqual(BoardLayout.page(after: 0, count: 3, translation: 900, predicted: 900, width: 1000), 0, "nothing before the first")
        XCTAssertEqual(BoardLayout.page(after: 0, count: 0, translation: -900, predicted: -900, width: 1000), 0)
        // The next one waiting, round the board, never the one shown.
        XCTAssertEqual(BoardLayout.nextWaiting(after: 0, waiting: [true, false, true]), 2)
        XCTAssertEqual(BoardLayout.nextWaiting(after: 2, waiting: [true, false, true]), 0)
        XCTAssertNil(BoardLayout.nextWaiting(after: 0, waiting: [true, false, false]))
        XCTAssertNil(BoardLayout.nextWaiting(after: 0, waiting: []))
        // The scroll stick: at rest inside the dead zone, up the text
        // for a tilt up, faster than in proportion as it tilts further.
        XCTAssertEqual(StickCurve.speed(0.1), 0)
        XCTAssertEqual(StickCurve.speed(-0.1), 0)
        XCTAssertEqual(StickCurve.speed(1), -StickCurve.fastest)
        XCTAssertEqual(StickCurve.speed(-1), StickCurve.fastest)
        XCTAssertLessThan(StickCurve.speed(-0.575), StickCurve.fastest / 2)
        XCTAssertGreaterThan(StickCurve.speed(-0.575), 0)
        let box = ScrollBox()
        box.end = 300
        XCTAssertEqual(box.moved(by: 120), 120)
        XCTAssertEqual(box.moved(by: 500), 300, "never past the end")
        XCTAssertEqual(box.moved(by: -900), 0, "nor before the start")
        // The pages follow the hand, and only a third of it past an end.
        XCTAssertEqual(BoardLayout.pull(-90, current: 1, count: 3), -90)
        XCTAssertEqual(BoardLayout.pull(90, current: 0, count: 3), 30)
        XCTAssertEqual(BoardLayout.pull(-90, current: 2, count: 3), -30)
        XCTAssertEqual(BoardLayout.pull(-90, current: 0, count: 3), -90)
    }

    func testACarouselKeepsItsPlaceAndMovesToANeighbourWhenItsTileIsTakenOff() throws {
        let tiles = ["r1", "r2", "r3"].map { BoardTile(item: .session(SessionRef(serverID: a, recordID: $0))) }
        var board = Board(name: "Work", tiles: tiles, carousel: true, shown: tiles[1].id)
        XCTAssertEqual(board.shownIndex, 1)
        let back = try JSONDecoder().decode(Board.self, from: JSONEncoder().encode(board))
        XCTAssertEqual(back, board)
        XCTAssertTrue(back.carousel)
        board.remove(tiles[0].id)
        XCTAssertEqual(board.shown, tiles[1].id, "another tile's removal leaves the one shown")
        board.remove(tiles[1].id)
        XCTAssertEqual(board.shown, tiles[2].id, "the one after takes its place")
        board.remove(tiles[2].id)
        XCTAssertNil(board.shown)
        XCTAssertEqual(board.shownIndex, 0)
        // A board saved before the carousel is a grid, at its first tile.
        let early = #"{"id":"22222222-2222-2222-2222-222222222222","name":"Old","created":0,"tiles":[],"columns":2}"#
        let old = try JSONDecoder().decode(Board.self, from: Data(early.utf8))
        XCTAssertFalse(old.carousel)
        XCTAssertNil(old.shown)
    }

    func testTheAddMenusChoicesIgnoreWhatAPullChangesOnACard() {
        let one = UnifiedSession(
            ref: SessionRef(serverID: a, recordID: "r1"),
            session: SessionView(id: "r1", project: "p", name: "one", kind: .claude, card: "working"),
            serverName: "Mac", stale: false)
        let same = UnifiedSession(
            ref: one.ref,
            session: SessionView(id: "r1", project: "p", name: "one", kind: .claude, card: "waiting on you"),
            serverName: "Mac", stale: true)
        XCTAssertEqual(SessionChoiceGroup.groups([one]), SessionChoiceGroup.groups([same]))
        let renamed = UnifiedSession(
            ref: one.ref, session: SessionView(id: "r1", project: "p", name: "two", kind: .claude),
            serverName: "Mac", stale: false)
        XCTAssertNotEqual(SessionChoiceGroup.groups([one]), SessionChoiceGroup.groups([renamed]))
        XCTAssertEqual(SessionChoiceGroup.groups([one]).map(\.host), ["Mac"])
    }

    func testAFileWindowRequestReachesTheOpenWindowOnItsFile() {
        let file = FileRef(serverID: a, projectID: "p", path: "a.rs")
        let other = FileRef(serverID: a, projectID: "p", path: "b.rs")
        let id = UUID()
        XCTAssertEqual(FileWindowRequest.open(on: file, among: [id: file, UUID(): other])?.id, id)
        XCTAssertNil(FileWindowRequest.open(on: other, among: [id: file]))
    }
}
