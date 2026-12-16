import Foundation
struct Old: Decodable { let agent: String }
let json = #"{"agent":"a","version":3,"closed_left_out":7,"items_cut":[1]}"#
print("swift extra keys:", try JSONDecoder().decode(Old.self, from: Data(json.utf8)))
