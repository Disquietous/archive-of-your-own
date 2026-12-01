import AppKit
import SwiftUI

// MARK: - Statistics (one source, in the reading pane)

/// The source picked in the Statistics list: its longest stories and its
/// most prolific authors, by works held and by words.
struct StatisticsSourceView: View {
    @Bindable var theme: AppTheme
    @Bindable var model: MacAppModel

    var body: some View {
        let _ = theme.uiFontScale  // track app text size so fonts refresh live
        if let source = model.statistics.selected {
            if source.works == 0 {
                EmptyStateMac(theme: theme, icon: "chart.bar", title: "Nothing from \(source.name) yet",
                              message: "Your library holds no works from this source.")
            } else {
                details(source)
            }
        } else {
            EmptyStateMac(theme: theme, icon: "chart.bar", title: "Select a source",
                          message: "Choose a source from the list to see its longest stories and most prolific authors.")
        }
    }

    private func details(_ source: SourceStatistics) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 24) {
                group("Longest stories") {
                    ForEach(source.longestWorks, id: \.workId) { work in
                        row(workLabel(work), value: words(work.words))
                    }
                }
                group("Authors with the most works") {
                    ForEach(source.authorsByWorks, id: \.name) { author in
                        row(authorLabel(author), value: author.works == 1 ? "1 work" : "\(author.works.formatted()) works")
                    }
                }
                group("Authors with the most words") {
                    ForEach(source.authorsByWords, id: \.name) { author in
                        row(authorLabel(author), value: words(author.words))
                    }
                }
            }
            .padding(24)
            .frame(maxWidth: 820, alignment: .leading)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func words(_ count: UInt64) -> String {
        count == 1 ? "1 word" : "\(count.formatted()) words"
    }

    /// "{library row id} {title} by {author}" as one run of text, so it
    /// wraps onto as many lines as the pane's width calls for and returns
    /// to one line when there is room.
    private func workLabel(_ work: StatisticsWork) -> Text {
        let id = Text(verbatim: String(work.workId)).foregroundStyle(theme.ink3)
        let title = Text(verbatim: work.title).fontWeight(.semibold).foregroundStyle(theme.ink)
        guard !work.authors.isEmpty else { return Text("\(id) \(title)") }
        let by = Text(verbatim: "by \(work.authors)").foregroundStyle(theme.ink2)
        return Text("\(id) \(title) \(by)")
    }

    private func authorLabel(_ author: StatisticsAuthor) -> Text {
        Text(verbatim: author.name).fontWeight(.semibold).foregroundStyle(theme.ink)
    }

    private func group(_ title: String, @ViewBuilder rows: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 8) {
            Text(title.uppercased())
                .font(Font(MacFont.ui(11, weight: .bold)))
                .foregroundStyle(theme.ink3)
            VStack(spacing: 0) {
                rows()
            }
            .background(theme.surface)
            .clipShape(RoundedRectangle(cornerRadius: 12))
            .overlay(RoundedRectangle(cornerRadius: 12).stroke(theme.line, lineWidth: 1))
        }
    }

    private func row(_ label: Text, value: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 16) {
            label
                .font(Font(MacFont.ui(14)))
                .multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
                .frame(maxWidth: .infinity, alignment: .leading)
                .textSelection(.enabled)
            Text(value)
                .font(Font(MacFont.ui(12.5, weight: .medium)))
                .monospacedDigit()
                .foregroundStyle(theme.ink3)
                .fixedSize()
        }
        .padding(.init(top: 11, leading: 14, bottom: 11, trailing: 14))
        .overlay(alignment: .bottom) { theme.line.frame(height: 1) }
    }
}
