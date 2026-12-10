import Foundation
import GameController
import SwiftUI

/// What a game controller asks of the board in front: the meaning of
/// its buttons, apart from which buttons they are.
public enum GamepadAction: Equatable, Sendable {
    case previous
    case next
    case leftPane
    case rightPane
    /// The next session waiting on the owner.
    case nextWaiting
    /// The talk button went down, or came up: the microphone is on for
    /// the session shown while it is held.
    case talk(Bool)
    /// Take the word before the caret out of the prompt of the session
    /// shown.
    case deleteWord
    /// Start a new paragraph in that prompt, as the keys panel's
    /// paragraph key does.
    case paragraph
    /// The scroll stick is held off centre: move the text of the
    /// session shown by this many points, down its content when
    /// positive. Sent at every frame while the stick is held; `full`
    /// when the stick is held all the way over.
    case scroll(Double, full: Bool)
    /// The scroll stick was pressed in: back to the end of the text.
    case followEnd
}

/// What the scroll stick asks of one view of text.
enum StickEvent {
    /// Scroll by these points; `full` when the stick is all the way
    /// over, which is what it takes to leave the end of a conversation.
    case move(CGFloat, full: Bool)
    case pressed
}

/// The way from a game controller's scroll stick to the scroll view it
/// moves: a view of text registers under its window's id, and the
/// board hands the stick to the one it shows. Kept out of the observed
/// model, since a held stick speaks at every frame and nothing drawn
/// depends on it.
@MainActor
public final class StickScroll {
    private var targets: [UUID: (StickEvent) -> Void] = [:]

    func register(_ window: UUID, _ act: @escaping (StickEvent) -> Void) {
        targets[window] = act
    }

    func unregister(_ window: UUID) {
        targets[window] = nil
    }

    func send(_ event: StickEvent, to window: UUID) {
        targets[window]?(event)
    }
}

/// Where a scroll view stands, written at every frame of a scroll: a
/// reference, so writing it draws nothing.
final class ScrollBox {
    var y: CGFloat = 0
    var end: CGFloat = 0

    /// The offset `delta` further on, held to the content.
    func moved(by delta: CGFloat) -> CGFloat {
        y = min(max(y + delta, 0), max(end, 0))
        return y
    }
}

/// How the scroll stick's tilt becomes a speed.
public enum StickCurve {
    /// Tilts smaller than this are the stick at rest.
    public static let dead: Double = 0.3
    /// A tilt this far is the stick held all the way over.
    public static let full: Double = 0.9
    /// Points a second at full tilt.
    public static let fastest: Double = 1800

    /// Points a second down the content for a tilt of `y`, up being
    /// positive as the controller reports it: nothing inside the dead
    /// zone, then rising with the square of the tilt, so a small tilt
    /// reads a line at a time and a full one crosses a long answer.
    public static func speed(_ y: Double) -> Double {
        let size = abs(y)
        guard size > dead else { return 0 }
        let tilt = min((size - dead) / (1 - dead), 1)
        return (y > 0 ? -1 : 1) * tilt * tilt * fastest
    }
}

/// The game controllers paired with the device, read through the
/// system's own framework: each press becomes a `GamepadAction` for
/// whichever view claimed the controller last, so two boards on screen
/// do not both turn.
@MainActor
public final class Gamepad {
    public static let shared = Gamepad()

    private var claims: [(id: UUID, act: (GamepadAction) -> Void)] = []
    private var watching = false
    /// The pads whose sticks scroll, and the loop that scrolls while
    /// one is off centre.
    private var pads: [GCExtendedGamepad] = []
    private var scrolling: Task<Void, Never>?
    /// A trigger is held.
    private var talking = false

    /// Take the controller for `id`, ahead of any earlier claim.
    public func claim(_ id: UUID, _ act: @escaping (GamepadAction) -> Void) {
        claims.removeAll { $0.id == id }
        claims.append((id, act))
        watch()
    }

    /// Let go of it; the claim before, if any, has it again.
    public func release(_ id: UUID) {
        claims.removeAll { $0.id == id }
    }

    private func send(_ action: GamepadAction) {
        LaunchLog.note("gamepad \(action), \(claims.count) claim(s)")
        claims.last?.act(action)
    }

    /// The scroll stick moved: scroll at every frame until it is back
    /// at rest.
    private func tilted() {
        guard scrolling == nil, StickCurve.speed(tilt) != 0 else { return }
        LaunchLog.note("gamepad scroll starts at \(tilt), \(claims.count) claim(s)")
        scrolling = Task { [weak self] in
            var last = ContinuousClock.now
            while let self, StickCurve.speed(self.tilt) != 0, !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(16))
                let now = ContinuousClock.now
                let passed = min(Double((now - last).components.attoseconds) / 1e18, 0.1)
                last = now
                let tilt = self.tilt
                self.claims.last?.act(
                    .scroll(StickCurve.speed(tilt) * passed, full: abs(tilt) >= StickCurve.full))
            }
            self?.scrolling = nil
        }
    }

    /// The tilt that scrolls: whichever stick is held further, read
    /// from the sticks as they stand now. A change the system never
    /// reported, as when the window lost the controller with a stick
    /// held, would otherwise scroll for ever.
    private var tilt: Double {
        pads.flatMap { [Double($0.leftThumbstick.yAxis.value), Double($0.rightThumbstick.yAxis.value)] }
            .max { abs($0) < abs($1) } ?? 0
    }

    private func watch() {
        guard !watching else { return }
        watching = true
        NotificationCenter.default.addObserver(
            forName: .GCControllerDidConnect, object: nil, queue: .main
        ) { [weak self] note in
            guard let controller = note.object as? GCController else { return }
            MainActor.assumeIsolated { self?.wire(controller) }
        }
        LaunchLog.note("gamepad watching, \(GCController.controllers().count) controller(s) now")
        GCController.controllers().forEach(wire)
    }

    /// The buttons' meanings: the pad turns the board, the bumpers open
    /// and close the side panes, Y goes to what is waiting, X takes a word off the prompt, B starts a paragraph in it, and a
    /// trigger is held to talk, and either stick scrolls the text
    /// of the session shown, pressed in to go back to its end. Nothing
    /// else is read.
    private func wire(_ controller: GCController) {
        LaunchLog.note(
            "gamepad connected: \(controller.productCategory), extended \(controller.extendedGamepad != nil)")
        guard let pad = controller.extendedGamepad else { return }
        let on: (GCControllerButtonInput, GamepadAction) -> Void = { [weak self] button, action in
            button.pressedChangedHandler = { _, _, pressed in
                guard pressed else { return }
                MainActor.assumeIsolated { self?.send(action) }
            }
        }
        on(pad.dpad.left, .previous)
        on(pad.dpad.right, .next)
        on(pad.leftShoulder, .leftPane)
        on(pad.rightShoulder, .rightPane)
        on(pad.buttonY, .nextWaiting)
        on(pad.buttonX, .deleteWord)
        on(pad.buttonB, .paragraph)
        // Either trigger is the talk button: held while either is down.
        for trigger in [pad.leftTrigger, pad.rightTrigger] {
            trigger.pressedChangedHandler = { [weak self, weak pad] _, _, _ in
                MainActor.assumeIsolated {
                    guard let self, let pad else { return }
                    let held = pad.leftTrigger.isPressed || pad.rightTrigger.isPressed
                    guard held != self.talking else { return }
                    self.talking = held
                    self.send(.talk(held))
                }
            }
        }
        if !pads.contains(where: { $0 === pad }) { pads.append(pad) }
        pad.leftThumbstick.yAxis.valueChangedHandler = { [weak self] _, _ in
            MainActor.assumeIsolated { self?.tilted() }
        }
        pad.rightThumbstick.yAxis.valueChangedHandler = { [weak self] _, _ in
            MainActor.assumeIsolated { self?.tilted() }
        }
        if let press = pad.leftThumbstickButton { on(press, .followEnd) }
        if let press = pad.rightThumbstickButton { on(press, .followEnd) }
    }
}

extension View {
    /// Ask the system to hand a game controller's presses to the app
    /// while this view has the focus, rather than moving the focus with
    /// them. Only the headset decides this per view.
    @ViewBuilder
    func takesGamepad() -> some View {
        #if os(visionOS)
        handlesGameControllerEvents(matching: .gamepad)
        #else
        self
        #endif
    }
}
