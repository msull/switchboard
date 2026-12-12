import Foundation

// The shape of `TicketDecisionView`: explicit `CodingKeys`, synthesized `init(from:)`.
struct Decision: Decodable {
    let id: String
    let needsNote: [String]
    enum CodingKeys: String, CodingKey {
        case id
        case needsNote = "needs_note"
    }
}

let json = #"{"id":"d1","needs_note":[],"selection":"points 1, 3 of 10","nested":{"a":[1]}}"#
do {
    let d = try JSONDecoder().decode(Decision.self, from: Data(json.utf8))
    print("decoded id=\(d.id) needsNote=\(d.needsNote)")
} catch {
    print("failed: \(error)")
}
