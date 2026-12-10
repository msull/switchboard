import SwiftUI

#if os(visionOS)
import UIKit

/// A view that asks the system to make its window a size, when it first
/// has a window and whenever the size asked for changes. SwiftUI gives a
/// window a default size and no way to change it afterwards; the scene
/// under it does.
private struct WindowSizer: UIViewRepresentable {
    let size: CGSize

    final class Probe: UIView {
        var wanted: CGSize? {
            didSet { if wanted != oldValue { apply() } }
        }

        override func didMoveToWindow() {
            super.didMoveToWindow()
            apply()
        }

        private func apply() {
            guard let wanted, let scene = window?.windowScene else { return }
            scene.requestGeometryUpdate(.Vision(size: wanted)) { error in
                LaunchLog.note("window size refused: \(error.localizedDescription)")
            }
        }
    }

    func makeUIView(context: Context) -> Probe {
        let probe = Probe()
        probe.isUserInteractionEnabled = false
        probe.wanted = size
        return probe
    }

    func updateUIView(_ probe: Probe, context: Context) {
        probe.wanted = size
    }
}
#endif

extension View {
    /// Ask for the window this view is in to be `size`, now and each
    /// time `size` changes; a size the user sets by hand in between is
    /// left alone. Only the headset's windows are sized this way.
    @ViewBuilder
    func windowSize(_ size: CGSize) -> some View {
        #if os(visionOS)
        background(WindowSizer(size: size).frame(width: 0, height: 0))
        #else
        self
        #endif
    }
}
