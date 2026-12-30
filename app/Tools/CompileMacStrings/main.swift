import Foundation

// Compile the manual string units used by the Mac interface. The app bundle
// and the command-line screenshot tool can then share the same translations.
// String(reflecting:) quotes every key and value as a Swift string literal.
struct Catalog: Decodable {
    struct Entry: Decodable {
        struct Translation: Decodable {
            struct Unit: Decodable {
                let state, value: String
            }
            let stringUnit: Unit
        }
        let localizations: [String: Translation]
    }
    let sourceLanguage: String
    let strings: [String: Entry]
}

let input = URL(fileURLWithPath: CommandLine.arguments[1])
let output = URL(fileURLWithPath: CommandLine.arguments[2])
let catalog = try JSONDecoder().decode(Catalog.self, from: Data(contentsOf: input))
var tables: [String: [String]] = [:]
for key in catalog.strings.keys.sorted() {
    guard let entry = catalog.strings[key] else { continue }
    for (language, translation) in entry.localizations where language != catalog.sourceLanguage {
        let unit = translation.stringUnit
        guard unit.state == "translated", !unit.value.isEmpty else { continue }
        tables[language, default: []].append("        \(String(reflecting: key)): \(String(reflecting: unit.value)),")
    }
}
var lines = ["// Generated from Localizable.xcstrings.", "enum MacStrings {",
             "    static let translations: [String: [String: String]] = ["]
for language in tables.keys.sorted() {
    lines.append("    \(String(reflecting: language)): [")
    lines.append(contentsOf: tables[language, default: []])
    lines.append("    ],")
}
lines.append("    ]\n}\n")
try lines.joined(separator: "\n").write(to: output, atomically: true, encoding: .utf8)
