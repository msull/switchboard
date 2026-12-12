Question: Does a Swift `Decodable` struct with explicit `CodingKeys` still decode JSON that carries keys it does not declare?
Answer: Yes, the extra keys (a string and a nested object) are ignored and the declared fields decode.

# Unknown keys and the device client

The port gains a field that `TicketDecisionView` does not declare. Run with `./run.sh`:

```
Apple Swift version 6.4.2 (swiftlang-6.4.2.1.9 clang-2100.4.1.1)
decoded id=d1 needsNote=[]
```

This is macOS Foundation, not the visionOS device build.

Recommendation: a new additive field needs no Swift change for the current client to keep decoding.
