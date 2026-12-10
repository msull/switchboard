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
    /// and close the side panes, Y goes to what is waiting, and the
    /// left trigger is held to talk. Nothing else is read.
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
        pad.leftTrigger.pressedChangedHandler = { [weak self] _, _, pressed in
            MainActor.assumeIsolated { self?.send(.talk(pressed)) }
        }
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
