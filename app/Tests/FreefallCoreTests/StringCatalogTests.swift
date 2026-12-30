import Foundation
import Testing

/// The catalog is also the handoff to translators. Validate the file that
/// ships, independently of the language of the person running the tests.
@Suite struct StringCatalogTests {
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

    static let app = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()

    @Test func simplifiedChineseCoversTheMacInterface() throws {
        let url = Self.app.appendingPathComponent("Resources/Localizable.xcstrings")
        let data = try #require(try? Data(contentsOf: url), "Missing macOS String Catalog")
        let catalog = try JSONDecoder().decode(Catalog.self, from: data)
        #expect(catalog.sourceLanguage == "en")
        let info = try Data(contentsOf: Self.app.appendingPathComponent("Resources/Freefall-Info.plist"))
        let plist = try #require(try PropertyListSerialization.propertyList(from: info, format: nil) as? [String: Any])
        let languages = try #require(plist["CFBundleLocalizations"] as? [String])
        #expect(languages.contains("zh-Hans"))
        #expect(languages.contains(catalog.sourceLanguage))
        for key in ["Pick your agent", "Settings", "History", "Ask Freefall to do something", "Use Background instead"] {
            #expect(catalog.strings[key] != nil, "Missing interface element: \(key)")
        }
        let token = try NSRegularExpression(pattern: #"%([0-9]+\$@|\.[0-9]+f)"#)
        func placeholders(_ value: String) -> [String] {
            token.matches(in: value, range: NSRange(value.startIndex..., in: value)).map {
                (value as NSString).substring(with: $0.range)
            }.sorted()
        }
        for (key, entry) in catalog.strings {
            let source = entry.localizations[catalog.sourceLanguage]?.stringUnit.value ?? key
            for language in languages where language != catalog.sourceLanguage {
                let unit = try #require(entry.localizations[language]?.stringUnit, "\(language) missing for \(key)")
                #expect(unit.state == "translated", "Unreviewed \(language) translation for \(key)")
                #expect(!unit.value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty, "Empty translation for \(key)")
                #expect(placeholders(source) == placeholders(unit.value), "Changed arguments for \(key)")
            }
        }
    }
}
