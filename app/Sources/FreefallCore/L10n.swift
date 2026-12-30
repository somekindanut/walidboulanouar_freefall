import Foundation

/// Text for the Mac app only. Keep protocol values, consent recipients,
/// preference keys, commands and stored task records in their original form.
package enum L10n {
    static func language(preferred: [String], arguments: [String]) -> String {
        // Unbundled clients, including swift test, keep their English output.
        // Only the sample-data renderers accept a language on the command line.
        if arguments.contains("--shot") || arguments.contains("--render-onboarding"),
           let i = arguments.firstIndex(of: "--ui-language"), i + 1 < arguments.count {
            return MacStrings.translations[arguments[i + 1]] == nil ? "en" : arguments[i + 1]
        }
        return preferred.first.flatMap { MacStrings.translations[$0] == nil ? nil : $0 } ?? "en"
    }

    package static let language: String = {
        let bundled = Bundle.main.object(forInfoDictionaryKey: "CFBundleLocalizations") != nil
        return language(preferred: bundled ? Bundle.main.preferredLocalizations : [], arguments: CommandLine.arguments)
    }()
    package static let isChinese = language == "zh-Hans"

    /// Only for names and fixed phrases supplied by Freefall. Titles, model
    /// answers and user data must never be used as localization keys.
    package static func label(_ source: String) -> String {
        text(Message(stringLiteral: source))
    }

    /// Turn Swift interpolation into positional placeholders for translators.
    /// The English source is available without the catalog.
    package struct Message: ExpressibleByStringInterpolation {
        package struct StringInterpolation: StringInterpolationProtocol {
            var key = ""
            var english = ""
            var values: [String] = []

            package init(literalCapacity: Int, interpolationCount: Int) {
                values.reserveCapacity(interpolationCount)
            }

            package mutating func appendLiteral(_ literal: String) {
                key += literal
                english += literal
            }

            package mutating func appendInterpolation<T>(_ argument: T) {
                let value = String(describing: argument)
                values.append(value)
                key += "%\(values.count)$@"
                english += value
            }
        }

        let key, english: String
        let values: [String]

        package init(stringLiteral value: String) {
            key = value
            english = value
            values = []
        }

        package init(stringInterpolation parts: StringInterpolation) {
            key = parts.key
            english = parts.english
            values = parts.values
        }
    }

    package static func text(_ message: Message, key: String? = nil) -> String {
        render(message, key: key, language: language)
    }

    package static func render(_ message: Message, key: String? = nil, language: String) -> String {
        guard let format = MacStrings.translations[language]?[key ?? message.key] else { return message.english }
        return interpolate(message, translation: format)
    }

    static func interpolate(_ message: Message, translation format: String) -> String {
        guard !format.isEmpty else { return message.english }
        if message.values.isEmpty && !format.contains("%") { return format }
        // Process the template once. A filename containing a placeholder or
        // a percent sign is literal data, never a second format string.
        var seen = Set<Int>()
        var valid = true
        let result = format.replacing(#/%([0-9]+)\$@/#) { match -> String in
            guard let number = Int(match.1), number > 0, number <= message.values.count,
                  seen.insert(number).inserted else {
                valid = false
                return ""
            }
            return message.values[number - 1]
        }
        return valid && seen.count == message.values.count ? result : message.english
    }
}

extension L10n {
    package static func mode(_ name: String) -> String {
        guard isChinese else { return name.capitalized }
        switch name {
        case "dry-run": return text("Dry-run")
        case "background": return text("Background")
        case "guide": return text("Guide")
        case "drive": return text("Drive")
        default: return name
        }
    }

    // A free-form confirmation can contain an exact action or a target name.
    // Translate only the complete stock questions, never the command inside.
    package static func confirmation(_ source: String, language: String = L10n.language) -> String {
        guard source.hasPrefix("This task ") else { return source }
        return render(Message(stringLiteral: source), language: language)
    }

    package static func spokenSummary(_ source: String) -> String {
        isChinese ? confirmation(source) : source.lowercased()
    }

    /// Known messages from the speech service and provider. Preserve any
    /// unrecognized error verbatim, including its diagnostic details.
    package static func notice(_ source: String) -> String {
        guard isChinese else { return source }
        if source.hasPrefix("Live needs a "), let pivot = source.range(of: " API key: add one in Settings > Models ("),
           source.hasSuffix("), then turn Live on again") {
            let company = source[..<pivot.lowerBound].dropFirst("Live needs a ".count)
            let account = source[pivot.upperBound...].dropLast("), then turn Live on again".count)
            return text("Live needs a \(company) API key: add one in Settings > Models (\(account)), then turn Live on again")
        }
        if source.hasPrefix("Download failed ("), source.hasSuffix("). Check your connection and try again.") {
            let why = source.dropFirst("Download failed (".count).dropLast("). Check your connection and try again.".count)
            return text("Download failed (\(why)). Check your connection and try again.")
        }
        return label(source)
    }
}
