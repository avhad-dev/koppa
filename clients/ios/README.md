# Koppa for iOS

A native SwiftUI task list and detail view over the wire types in `contracts/`. `Koppa.xcodeproj` uses Xcode 16 synchronized folders, so new files in `Koppa/` and `KoppaTests/` need no project edits.

- **Bundle identifier:** `invalid.unregistered.koppa` is a deliberate placeholder. No identifier or signing identity is registered, and signing is off.
- **Verification:** on a Mac with Xcode 16 or later, gate 10 builds for the simulator. Elsewhere the native target is reported `NOT_VERIFIED`, and `scripts/check-ios` only checks that the project is well formed and that the Swift types match the schemas. No milestone so far has compiled this code.
