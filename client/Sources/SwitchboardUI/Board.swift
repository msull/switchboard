import SwiftUI
import SwitchboardClientCore
import SwitchboardProtocol

// MARK: The model

/// A pin board: one window holding live tiles of sessions and files
/// from any host, all one size in a grid, in an order the user sets by
/// dragging, kept in the presentation state so a board closed and
/// opened again, or an app relaunched, shows the same tiles in the
/// same order.
public struct Board: Codable, Equatable, Sendable, Identifiable {
    public let id: UUID
    public var name: String
    public var tiles: [BoardTile]
    public var created: Date
    /// Tiles across; the rows follow from the count.
    public var columns: Int
    /// Shown as a carousel, one tile at full size with the others in a
    /// strip, rather than as the grid.
    public var carousel: Bool
    /// The tile the carousel shows; the first when it names none that
    /// is still on the board.
    public var shown: UUID?

    public init(
        id: UUID = UUID(), name: String, tiles: [BoardTile] = [], created: Date = Date(), columns: Int = 3,
        carousel: Bool = false, shown: UUID? = nil
    ) {
        self.id = id
        self.name = name
        self.tiles = tiles
        self.created = created
        self.columns = columns
        self.carousel = carousel
        self.shown = shown
    }

    enum CodingKeys: String, CodingKey {
        case id, name, tiles, created, columns, carousel, shown
    }

    /// Where the carousel stands in the order.
    public var shownIndex: Int {
        tiles.firstIndex { $0.id == shown } ?? 0
    }

    /// A board saved before the grid had a `columns` field, or before
    /// there was a carousel.
    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = try c.decode(UUID.self, forKey: .id)
        name = try c.decode(String.self, forKey: .name)
        tiles = try c.decodeIfPresent([BoardTile].self, forKey: .tiles) ?? []
        created = try c.decodeIfPresent(Date.self, forKey: .created) ?? Date()
        columns = try c.decodeIfPresent(Int.self, forKey: .columns) ?? 3
        carousel = try c.decodeIfPresent(Bool.self, forKey: .carousel) ?? false
        shown = try c.decodeIfPresent(UUID.self, forKey: .shown)
    }

    /// Take a tile off. A carousel that showed it turns to the tile
    /// after it, or to the new last one.
    public mutating func remove(_ tile: UUID) {
        guard let at = tiles.firstIndex(where: { $0.id == tile }) else { return }
        tiles.remove(at: at)
        if shown == tile {
            shown = tiles.isEmpty ? nil : tiles[min(at, tiles.count - 1)].id
        }
    }

    /// The column counts a board may have.
    public static let columnChoices = [2, 3, 4]
}

/// What a tile shows.
public enum BoardItem: Codable, Equatable, Hashable, Sendable {
    case session(SessionRef)
    case file(FileRef)
    /// A web page, at the address it was pinned at.
    case web(URL)
}

public struct BoardTile: Codable, Equatable, Sendable, Identifiable {
    public let id: UUID
    public let item: BoardItem

    public init(id: UUID = UUID(), item: BoardItem) {
        self.id = id
        self.item = item
    }

    enum CodingKeys: String, CodingKey {
        case id, item
    }
}

/// The grid and the reorder, pure so it is tested.
public enum BoardLayout {
    /// Rows the tiles take at `columns` across.
    public static func rows(count: Int, columns: Int) -> Int {
        max(1, (count + max(columns, 1) - 1) / max(columns, 1))
    }

    /// The size of every tile on a board of `size`: a column's share
    /// of the width, and the height shared by the rows, at most two
    /// in view, so a board with more rows scrolls.
    public static func tileSize(count: Int, columns: Int, in size: CGSize, spacing: CGFloat) -> CGSize {
        let columns = CGFloat(max(columns, 1))
        let rows = CGFloat(min(Self.rows(count: count, columns: Int(columns)), 2))
        return CGSize(
            width: max(0, (size.width - spacing * (columns - 1)) / columns),
            height: max(0, (size.height - spacing * (rows - 1)) / rows))
    }

    /// The top-left of slot `index` in the grid.
    public static func origin(of index: Int, columns: Int, tile: CGSize, spacing: CGFloat) -> CGPoint {
        let columns = max(columns, 1)
        return CGPoint(
            x: CGFloat(index % columns) * (tile.width + spacing),
            y: CGFloat(index / columns) * (tile.height + spacing))
    }

    /// The slot whose cell holds `point`, clamped to the tiles there
    /// are: where a tile dragged to `point` would land.
    public static func slot(at point: CGPoint, count: Int, columns: Int, tile: CGSize, spacing: CGFloat) -> Int {
        guard count > 0, tile.width > 0, tile.height > 0 else { return 0 }
        let columns = max(columns, 1)
        let column = Int((point.x / (tile.width + spacing)).rounded(.down))
        let row = Int((point.y / (tile.height + spacing)).rounded(.down))
        let index = max(row, 0) * columns + min(max(column, 0), columns - 1)
        return min(max(index, 0), count - 1)
    }

    /// Where a tile held over `point` would be put down: beside the
    /// tile under it, before that one when the point is on its left
    /// half and after it on its right.
    public static func drop(
        at point: CGPoint, count: Int, columns: Int, tile: CGSize, spacing: CGFloat
    ) -> (slot: Int, after: Bool) {
        let slot = Self.slot(at: point, count: count, columns: columns, tile: tile, spacing: spacing)
        let origin = Self.origin(of: slot, columns: columns, tile: tile, spacing: spacing)
        return (slot, point.x > origin.x + tile.width / 2)
    }

    /// The place in the order a tile taken from `from` ends at when it
    /// is put down before or after the tile in `slot`; `from` itself
    /// when that is where it already is.
    public static func landing(from: Int, slot: Int, after: Bool) -> Int {
        let gap = slot + (after ? 1 : 0)
        return gap > from ? gap - 1 : gap
    }

    /// `tiles` with the one at `from` moved to `to`.
    public static func reordered<T>(_ tiles: [T], from: Int, to: Int) -> [T] {
        guard tiles.indices.contains(from), tiles.indices.contains(to), from != to else { return tiles }
        var out = tiles
        let moved = out.remove(at: from)
        out.insert(moved, at: to)
        return out
    }

    /// How far the carousel's pages follow a swipe of `translation`:
    /// all the way, or a third of it where there is no page that way,
    /// so the end of the board is felt.
    public static func pull(_ translation: CGFloat, current: Int, count: Int) -> CGFloat {
        let past = (translation > 0 && current <= 0) || (translation < 0 && current >= count - 1)
        return past ? translation / 3 : translation
    }

    /// The first tile after `current` that is waiting on the owner,
    /// going round the board once; `nil` when none other is.
    public static func nextWaiting(after current: Int, waiting: [Bool]) -> Int? {
        guard !waiting.isEmpty else { return nil }
        return (1..<waiting.count)
            .map { (current + $0) % waiting.count }
            .first { waiting[$0] }
    }

    /// The page a swipe from `current` ends on: the next one when the
    /// page was carried a quarter of its `width`, or thrown so it
    /// would coast half of it, and the same one otherwise.
    public static func page(
        after current: Int, count: Int, translation: CGFloat, predicted: CGFloat, width: CGFloat
    ) -> Int {
        guard count > 0, width > 0 else { return 0 }
        var step = 0
        if translation < -width / 4 || predicted < -width / 2 {
            step = 1
        } else if translation > width / 4 || predicted > width / 2 {
            step = -1
        }
        return min(max(current + step, 0), count - 1)
    }
}

/// What a board window presents: the board, by id.
public struct BoardWindowRequest: Codable, Hashable, Sendable {
    public let board: UUID

    public init(board: UUID) {
        self.board = board
    }
}

// MARK: The window

/// A board's window: its tiles in a grid, each dragged by its bar to a
/// new place in the order, popped out to a window of its own by a tap,
/// and taken off the board by its cross.
public struct BoardView: View {
    @Bindable var model: BrowserModel
    let request: BoardWindowRequest
    @Environment(\.openWindow) private var openWindow
    @State private var renaming = false
    @State private var newName = ""
    @State private var addingPage = false
    @State private var newPage = ""
    /// The tile being dragged, where its bar was taken, how far it has
    /// moved, and the tile it would be put down beside. Nothing else
    /// moves until it is let go: a mark in the gap shows where it goes.
    @State private var drag: Drag?

    struct Drag: Equatable {
        let tile: UUID
        let from: Int
        var translation: CGSize
        var slot: Int
        var after: Bool

        /// Where in the order it would land.
        var to: Int { BoardLayout.landing(from: from, slot: slot, after: after) }
    }

    static let spacing: CGFloat = 12
    /// The board window's size as a grid, which it opens at.
    static let gridSize = CGSize(width: 1500, height: 900)
    /// Its size as a carousel: a card window's 580 by 900 for the card
    /// shown, plus the neighbours' edges at the sides and the board's
    /// bar and strip above.
    static let carouselSize = CGSize(
        width: 580 + 2 * (BoardCarousel.peek + BoardCarousel.spacing) + 24, height: 900 + 100)
    /// How wide the mark in the gap a dragged tile will go into is.
    static let mark: CGFloat = 6
    /// The grid's coordinate space, which a drag reports its place in.
    static let space = "board"

    public init(model: BrowserModel, request: BoardWindowRequest) {
        self.model = model
        self.request = request
    }

    private var board: Board? { model.boards.first { $0.id == request.board } }

    public var body: some View {
        VStack(spacing: 8) {
            header
            if let board, board.carousel {
                BoardCarousel(model: model, board: board)
            } else {
            GeometryReader { geometry in
                let tiles = board?.tiles ?? []
                let columns = board?.columns ?? 3
                let tile = BoardLayout.tileSize(count: tiles.count, columns: columns, in: geometry.size, spacing: Self.spacing)
                let rows = BoardLayout.rows(count: tiles.count, columns: columns)
                let grid = ZStack(alignment: .topLeading) {
                    Color.clear.frame(
                        width: geometry.size.width,
                        height: CGFloat(rows) * tile.height + CGFloat(rows - 1) * Self.spacing)
                    if let drag, drag.to != drag.from {
                        let origin = BoardLayout.origin(of: drag.slot, columns: columns, tile: tile, spacing: Self.spacing)
                        Capsule()
                            .fill(Color.accentColor)
                            .frame(width: Self.mark, height: tile.height)
                            .offset(
                                x: origin.x + (drag.after ? tile.width + Self.spacing / 2 : -Self.spacing / 2)
                                    - Self.mark / 2,
                                y: origin.y)
                            .zIndex(2)
                            .allowsHitTesting(false)
                    }
                    ForEach(tiles) { item in
                        let index = tiles.firstIndex { $0.id == item.id } ?? 0
                        let origin = BoardLayout.origin(of: index, columns: columns, tile: tile, spacing: Self.spacing)
                        let lifted = drag?.tile == item.id
                        TileView(model: model, board: request.board, tile: item, lifted: lifted) { gesture in
                            dragged(item, gesture, tiles: tiles, columns: columns, tile: tile)
                        } ended: {
                            dropped(tiles: tiles)
                        }
                        .frame(width: tile.width, height: tile.height)
                        .offset(
                            x: origin.x + (lifted ? drag?.translation.width ?? 0 : 0),
                            y: origin.y + (lifted ? drag?.translation.height ?? 0 : 0))
                        .zIndex(lifted ? 1 : 0)
                        .animation(lifted ? nil : .snappy, value: index)
                    }
                }
                .coordinateSpace(name: Self.space)
                // A scroll view clips what leaves its content, which is
                // where a dragged tile goes, so the grid scrolls only
                // when it must.
                if rows > 2 {
                    ScrollView { grid }
                } else {
                    grid
                }
            }
            }
        }
        .padding(12)
        // The window takes the view's shape as the view is chosen: wide
        // for the grid, and for the carousel a card's own, taller than
        // wide, with room for the neighbours' edges. It is asked for
        // only when the view changes, so a size set by hand stays.
        .windowSize(board?.carousel == true ? Self.carouselSize : Self.gridSize)
        .navigationTitle(board?.name ?? "Board")
        .onAppear { model.boardAppeared(request.board) }
        .onDisappear { model.boardClosed(request.board) }
        .alert("Rename the board", isPresented: $renaming) {
            TextField("Name", text: $newName)
            Button("Rename") { model.renameBoard(request.board, to: newName) }
            Button("Cancel", role: .cancel) {}
        }
        .alert("Add a web page", isPresented: $addingPage) {
            TextField("Address", text: $newPage)
                .autocorrectionDisabled()
            Button("Add") {
                if let url = WebAddress.parse(newPage) { pin(url) }
            }
            Button("Cancel", role: .cancel) {}
        }
        // A link dragged here from Safari or another app is pinned.
        .dropDestination(for: URL.self) { urls, _ in
            let pages = urls.filter(WebAddress.isWeb)
            pages.forEach(pin)
            return !pages.isEmpty
        }
    }

    private func pin(_ url: URL) {
        model.notePage(url)
        model.addTile(.web(url), to: request.board)
    }

    private func dragged(_ item: BoardTile, _ gesture: DragGesture.Value, tiles: [BoardTile], columns: Int, tile: CGSize) {
        guard let from = tiles.firstIndex(where: { $0.id == item.id }) else { return }
        // It lands beside the tile under the finger, on the side of
        // that tile the finger is on.
        let drop = BoardLayout.drop(
            at: gesture.location, count: tiles.count, columns: columns, tile: tile, spacing: Self.spacing)
        if drag?.tile != item.id {
            drag = Drag(
                tile: item.id, from: from, translation: gesture.translation, slot: drop.slot, after: drop.after)
        } else {
            drag?.translation = gesture.translation
            drag?.slot = drop.slot
            drag?.after = drop.after
        }
    }

    private func dropped(tiles: [BoardTile]) {
        guard let drag else { return }
        withAnimation(.snappy) {
            model.moveTile(drag.tile, on: request.board, to: drag.to)
            self.drag = nil
        }
    }

    private var header: some View {
        HStack {
            Text(board?.name ?? "Board").font(.title2.bold())
            Spacer()
            Picker("View", selection: carousel) {
                Label("Grid", systemImage: "square.grid.2x2").tag(false)
                Label("Carousel", systemImage: "rectangle.portrait.on.rectangle.portrait").tag(true)
            }
            .pickerStyle(.segmented)
            .labelStyle(.iconOnly)
            .frame(width: 110)
            .help("Every tile in a grid, or one at full size with the others in a strip")
            if board?.carousel != true {
                Picker("Columns", selection: columns) {
                    ForEach(Board.columnChoices, id: \.self) { n in
                        Text("\(n)").tag(n)
                    }
                }
                .pickerStyle(.segmented)
                .frame(width: 150)
                .help("Tiles across")
            }
            AddSessionMenu(model: model, board: request.board).equatable()
            Button {
                newPage = ""
                addingPage = true
            } label: {
                Label("Add page", systemImage: "globe")
            }
            .help("Pin a web page to the board by its address")
            Button {
                newName = board?.name ?? ""
                renaming = true
            } label: {
                Image(systemName: "pencil")
            }
            .accessibilityLabel("Rename")
            Button {
                openWindow(id: MainWindow.id, value: MainWindow.value)
            } label: {
                Image(systemName: "rectangle.grid.2x2")
            }
            .accessibilityLabel("Sessions")
            .help("The main window, with every session and board")
        }
    }

    private var columns: Binding<Int> {
        Binding(
            get: { board?.columns ?? 3 },
            set: { model.setColumns($0, on: request.board) })
    }

    private var carousel: Binding<Bool> {
        Binding(
            get: { board?.carousel ?? false },
            set: { model.setCarousel($0, on: request.board) })
    }
}

// MARK: The carousel

/// A board as a carousel: one tile at full size, a session as the card
/// its own window shows, side panes and all, with the edges of the
/// tiles before and after it in view. A strip above names every tile
/// and marks the one shown; a tap there, a tap on a neighbour's edge
/// or a swipe across the card moves along the board.
struct BoardCarousel: View {
    @Bindable var model: BrowserModel
    let board: Board
    @Environment(\.openWindow) private var openWindow
    /// How far the pages have followed the swipe in hand.
    @State private var pull: CGFloat = 0
    /// Whether the drag in hand is a swipe along the board: decided as
    /// it starts, so a scroll down the card that drifts sideways never
    /// turns the page.
    @State private var swiping: Bool?
    @GestureState private var held = false
    /// This view's claim on a game controller.
    @State private var claim = UUID()

    /// How much of a neighbour shows at each side.
    static let peek: CGFloat = 64
    static let spacing: CGFloat = 16

    var body: some View {
        VStack(spacing: 8) {
            strip
            if board.tiles.isEmpty {
                ContentUnavailableView(
                    "Nothing pinned", systemImage: "pin",
                    description: Text("Add a session or a page from the board's bar."))
            } else {
                GeometryReader { geometry in
                    pages(in: geometry.size)
                }
            }
        }
        .takesGamepad()
        .onAppear { takeGamepad() }
        .onDisappear {
            Gamepad.shared.release(claim)
            model.dictationWindowClosed(claim)
        }
    }

    /// The controller goes to the board last opened or last turned by
    /// hand. The claim reads the board afresh at each press: the one
    /// this view was drawn with would be the board as it then stood.
    private func takeGamepad() {
        let id = board.id
        Gamepad.shared.claim(claim) { [model, claim] action in
            // Letting go ends the talk whatever the board shows by then.
            if action == .talk(false) {
                Task { await model.pushToTalk(nil, from: claim) }
                return
            }
            guard let board = model.boards.first(where: { $0.id == id }), !board.tiles.isEmpty else { return }
            let current = board.shownIndex
            var target: Int?
            switch action {
            // The stick goes to the text of the tile shown, which is
            // registered under the tile's id.
            case .scroll(let points, let full):
                model.stick.send(.move(points, full: full), to: board.tiles[current].id)
            case .followEnd:
                model.stick.send(.pressed, to: board.tiles[current].id)
            case .previous: target = current - 1
            case .next: target = current + 1
            case .nextWaiting:
                target = BoardLayout.nextWaiting(after: current, waiting: board.tiles.map { tile in
                    guard case .session(let ref) = tile.item else { return false }
                    return model.store.sessions.first { $0.ref == ref }?.session.waiting ?? false
                })
            case .leftPane, .rightPane:
                if case .session(let ref) = board.tiles[current].item {
                    model.togglePane(leading: action == .leftPane, for: ref)
                }
            case .talk, .deleteWord, .paragraph:
                // Only a session with a prompt to talk into, on a host
                // this device may send to.
                if case .session(let ref) = board.tiles[current].item,
                    model.store.sessions.first(where: { $0.ref == ref })?.session.kind == .claude,
                    model.scope(for: ref) == .control
                {
                    // The keys the keys panel has, on the same field.
                    if action == .deleteWord {
                        model.press(.deleteWord, on: ref)
                    } else if action == .paragraph {
                        model.press(.paragraph, on: ref)
                    } else {
                        Task { await model.pushToTalk(ref, from: claim) }
                    }
                }
            }
            if let target, board.tiles.indices.contains(target) {
                withAnimation(.snappy) { model.showTile(board.tiles[target].id, on: id) }
            }
        }
    }

    private func pages(in size: CGSize) -> some View {
        let current = board.shownIndex
        let width = max(0, size.width - 2 * (Self.peek + Self.spacing))
        return ZStack(alignment: .topLeading) {
            ForEach(Array(board.tiles.enumerated()), id: \.element.id) { index, tile in
                // Only the page shown and the one each side are live.
                if abs(index - current) <= 1 {
                    CarouselPage(model: model, tile: tile, current: index == current) {
                        show(index)
                    }
                    .frame(width: width, height: size.height)
                    .scaleEffect(index == current ? 1 : 0.94)
                    .opacity(index == current ? 1 : 0.5)
                    .offset(x: Self.peek + Self.spacing + CGFloat(index - current) * (width + Self.spacing) + pull)
                }
            }
        }
        .frame(width: size.width, height: size.height, alignment: .topLeading)
        .clipped()
        .simultaneousGesture(
            DragGesture(minimumDistance: 24)
                .updating($held) { _, held, _ in held = true }
                .onChanged { value in
                    if swiping == nil {
                        swiping = abs(value.translation.width) > abs(value.translation.height) * 1.5
                    }
                    guard swiping == true else { return }
                    pull = BoardLayout.pull(value.translation.width, current: current, count: board.tiles.count)
                }
                .onEnded { value in
                    guard swiping == true else { return }
                    show(BoardLayout.page(
                        after: current, count: board.tiles.count, translation: value.translation.width,
                        predicted: value.predictedEndTranslation.width, width: width))
                })
        // A drag the system took away never ends, so the pages are
        // let go here.
        .onChange(of: held) { _, held in
            guard !held else { return }
            swiping = nil
            if pull != 0 { withAnimation(.snappy) { pull = 0 } }
        }
    }

    private func show(_ index: Int) {
        guard board.tiles.indices.contains(index) else { return }
        takeGamepad()
        withAnimation(.snappy) {
            pull = 0
            model.showTile(board.tiles[index].id, on: board.id)
        }
    }

    private var strip: some View {
        ScrollViewReader { proxy in
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 6) {
                    ForEach(Array(board.tiles.enumerated()), id: \.element.id) { index, tile in
                        chip(tile, index: index)
                    }
                }
                .padding(.horizontal, 2)
            }
            .onChange(of: board.shownIndex) { _, index in
                guard board.tiles.indices.contains(index) else { return }
                withAnimation(.snappy) { proxy.scrollTo(board.tiles[index].id, anchor: .center) }
            }
        }
    }

    private func chip(_ tile: BoardTile, index: Int) -> some View {
        let shown = index == board.shownIndex
        return Button {
            show(index)
        } label: {
            HStack(spacing: 5) {
                Image(systemName: symbol(of: tile.item)).font(.caption)
                Text(model.title(of: tile.item)).font(.callout).lineLimit(1)
                if waiting(tile.item) {
                    Circle().fill(.orange).frame(width: 8, height: 8)
                        .accessibilityLabel("Waiting on you")
                }
            }
            .frame(maxWidth: 220)
        }
        .buttonStyle(.bordered)
        .controlSize(.small)
        .tint(shown ? .accentColor : nil)
        .id(tile.id)
        .contextMenu {
            Button {
                open(tile.item)
            } label: {
                Label("Open as a window", systemImage: "arrow.up.forward.square")
            }
            Button(role: .destructive) {
                model.removeTile(tile.id, from: board.id)
            } label: {
                Label("Take off the board", systemImage: "xmark")
            }
        }
    }

    private func symbol(of item: BoardItem) -> String {
        switch item {
        case .session: return "bubble.left"
        case .file: return "doc.text"
        case .web: return "globe"
        }
    }

    private func waiting(_ item: BoardItem) -> Bool {
        guard case .session(let ref) = item else { return false }
        return model.store.sessions.first { $0.ref == ref }?.session.waiting ?? false
    }

    private func open(_ item: BoardItem) {
        switch item {
        case .session(let ref): openWindow(value: model.windowRequest(for: ref))
        case .file(let ref): openWindow(value: model.fileWindowRequest(for: ref, line: nil))
        case .web(let url): openWindow(value: WebWindowRequest(url: url))
        }
    }
}

/// One page of the carousel. The one shown is live and, for a session,
/// carries the card's side panes; a neighbour is only looked at, and a
/// tap on it turns to it.
struct CarouselPage: View {
    @Bindable var model: BrowserModel
    let tile: BoardTile
    let current: Bool
    let chosen: () -> Void

    var body: some View {
        content
            .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
            .clipShape(RoundedRectangle(cornerRadius: 14))
            .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 14))
            .allowsHitTesting(current)
            .overlay {
                if !current {
                    Color.clear
                        .contentShape(RoundedRectangle(cornerRadius: 14))
                        .onTapGesture(perform: chosen)
                        .accessibilityLabel("Show \(model.title(of: tile.item))")
                }
            }
    }

    @ViewBuilder
    private var content: some View {
        switch tile.item {
        case .session(let ref):
            CardWindowView(
                model: model, request: CardWindowRequest(id: tile.id, ref: ref), embedded: true, panes: current)
        case .file(let ref):
            FileWindowView(model: model, request: FileWindowRequest(id: tile.id, ref: ref), embedded: true)
        case .web(let url):
            WebPaneView(model: model, url: url).padding(6)
        }
    }
}

/// One tile: a bar to drag it by, with its name, a button to open it
/// as a window, and a cross; the content below it, live. Lifted, it
/// grows a little, casts a shadow and takes a border, so the one in
/// hand is unmistakable.
struct TileView: View {
    @Bindable var model: BrowserModel
    let board: UUID
    let tile: BoardTile
    let lifted: Bool
    let changed: (DragGesture.Value) -> Void
    let ended: () -> Void
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        VStack(spacing: 0) {
            bar
            content
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .clipped()
        }
        .background(.regularMaterial, in: RoundedRectangle(cornerRadius: 14))
        .overlay {
            RoundedRectangle(cornerRadius: 14)
                .strokeBorder(Color.accentColor, lineWidth: lifted ? 3 : 0)
        }
        .scaleEffect(lifted ? 1.04 : 1)
        .shadow(color: .black.opacity(lifted ? 0.35 : 0), radius: lifted ? 24 : 0, y: lifted ? 12 : 0)
        .animation(.snappy, value: lifted)
    }

    private var bar: some View {
        HStack(spacing: 6) {
            Image(systemName: "line.3.horizontal").foregroundStyle(.secondary)
            Text(title).font(.caption.bold()).lineLimit(1)
            Spacer(minLength: 0)
            Button {
                switch tile.item {
                case .session(let ref): openWindow(value: model.windowRequest(for: ref))
                case .file(let ref): openWindow(value: model.fileWindowRequest(for: ref, line: nil))
                case .web(let url): openWindow(value: WebWindowRequest(url: url))
                }
            } label: {
                Image(systemName: "arrow.up.forward.square").font(.caption)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Open as a window")
            Button {
                model.removeTile(tile.id, from: board)
            } label: {
                Image(systemName: "xmark").font(.caption)
            }
            .buttonStyle(.plain)
            .accessibilityLabel("Take off the board")
        }
        .padding(.horizontal, 10)
        .padding(.vertical, 8)
        .background(lifted ? AnyShapeStyle(Color.accentColor.opacity(0.25)) : AnyShapeStyle(.thinMaterial))
        .contentShape(Rectangle())
        .gesture(
            DragGesture(minimumDistance: 6, coordinateSpace: .named(BoardView.space))
                .onChanged { changed($0) }
                .onEnded { _ in ended() })
    }

    private var title: String { model.title(of: tile.item) }

    @ViewBuilder
    private var content: some View {
        switch tile.item {
        case .session(let ref):
            CardWindowView(model: model, request: CardWindowRequest(id: tile.id, ref: ref), embedded: true)
        case .file(let ref):
            FileWindowView(model: model, request: FileWindowRequest(id: tile.id, ref: ref), embedded: true)
        case .web(let url):
            WebPaneView(model: model, url: url).padding(6)
        }
    }
}

/// A session a board's add menu offers: what the menu shows and
/// nothing a pull changes every two seconds.
public struct SessionChoice: Equatable, Identifiable, Sendable {
    public let ref: SessionRef
    public let name: String
    public var id: SessionRef { ref }
}

/// The choices of one host, in the list's order.
public struct SessionChoiceGroup: Equatable, Identifiable, Sendable {
    public let host: String
    public let sessions: [SessionChoice]
    public var id: String { host }

    public static func groups(_ sessions: [UnifiedSession]) -> [SessionChoiceGroup] {
        let byHost = Dictionary(grouping: sessions, by: \.serverName)
        return byHost.keys.sorted().map { host in
            SessionChoiceGroup(
                host: host,
                sessions: (byHost[host] ?? []).map { SessionChoice(ref: $0.ref, name: $0.session.name) })
        }
    }
}

/// The menu that puts a session on a board. It reads only the choices,
/// never the store: a menu whose body is re-evaluated while open
/// scrolls back to its top, and the store changes on every pull.
struct AddSessionMenu: View, Equatable {
    @Bindable var model: BrowserModel
    let board: UUID

    static func == (lhs: AddSessionMenu, rhs: AddSessionMenu) -> Bool {
        lhs.board == rhs.board && lhs.model.sessionChoices == rhs.model.sessionChoices
    }

    var body: some View {
        Menu {
            ForEach(model.sessionChoices) { group in
                Section(group.host) {
                    ForEach(group.sessions) { choice in
                        Button(choice.name) { model.addTile(.session(choice.ref), to: board) }
                    }
                }
            }
            if model.sessionChoices.isEmpty {
                Text("No sessions from a connected host")
            }
        } label: {
            Label("Add session", systemImage: "plus")
        }
        .help("Put a session on the board; a file goes on from its window")
    }
}

/// The menu that puts a session or file on a board, from a card or a
/// file window: one entry per board, and a new board named after the
/// item.
struct PinToBoardMenu: View {
    @Bindable var model: BrowserModel
    let item: BoardItem
    let name: String

    var body: some View {
        Menu {
            ForEach(model.boards) { board in
                Button(board.name) { model.addTile(item, to: board.id) }
            }
            Divider()
            Button("New board") {
                let board = model.addBoard(named: name)
                model.addTile(item, to: board.id)
            }
        } label: {
            Image(systemName: "pin").font(.caption)
        }
        .buttonStyle(.bordered)
        .buttonBorderShape(.circle)
        .controlSize(.mini)
        .accessibilityLabel("Pin to a board")
        .help("Put this on a board, where it stays until taken off")
    }
}
