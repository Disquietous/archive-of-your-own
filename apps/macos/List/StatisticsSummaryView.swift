import AppKit
import SwiftUI

// MARK: - Statistics (the whole library, in the list pane)

/// The library at a glance: its size on disk, how many works it holds,
/// and each source with its share. Picking a source shows its details in
/// the reading pane. While the figures are being calculated the step in
/// hand is shown above them.
struct StatisticsSummaryView: View {
    @Bindable var theme: AppTheme
    @Bindable var model: MacAppModel

    var body: some View {
        let _ = theme.uiFontScale  // track app text size so fonts refresh live
        let statistics = model.statistics
        ScrollView {
            VStack(alignment: .leading, spacing: 0) {
                if let progress = statistics.progress {
                    progressBlock(progress)
                }
                if let held = statistics.statistics {
                    HStack(spacing: 11) {
                        statCard(held.sizeDisplay, "Library size")
                        statCard(held.totalWorks.formatted(), held.totalWorks == 1 ? "Work" : "Works")
                    }
                    .padding(.init(top: 16, leading: 16, bottom: 14, trailing: 16))
                    Text("SOURCES")
                        .font(Font(MacFont.ui(11, weight: .bold)))
                        .foregroundStyle(theme.ink3)
                        .padding(.init(top: 4, leading: 16, bottom: 7, trailing: 16))
                    theme.line.frame(height: 1)
                    ForEach(held.sources, id: \.source) { source in
                        sourceRow(source)
                    }
                }
            }
        }
    }

    private func progressBlock(_ progress: StatisticsModel.Progress) -> some View {
        VStack(alignment: .leading, spacing: 7) {
            ProgressView(value: Double(progress.step), total: Double(max(progress.total, 1)))
                .progressViewStyle(.linear)
                .tint(theme.accent)
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(progress.label)
                    .font(Font(MacFont.ui(12, weight: .medium)))
                    .foregroundStyle(theme.ink2)
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 0)
                if progress.total > 0 {
                    Text("\(progress.step) of \(progress.total)")
                        .font(Font(MacFont.ui(12, weight: .semibold)))
                        .monospacedDigit()
                        .foregroundStyle(theme.ink3)
                        .fixedSize()
                }
            }
        }
        .padding(.init(top: 14, leading: 16, bottom: 12, trailing: 16))
        .overlay(alignment: .bottom) { theme.line.frame(height: 1) }
    }

    private func statCard(_ value: String, _ label: String) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(value)
                .font(Font(MacFont.serif(26, weight: .semibold)))
                .foregroundStyle(theme.accent)
                .lineLimit(1)
                .minimumScaleFactor(0.6)
            Text(label)
                .font(Font(MacFont.ui(12, weight: .semibold)))
                .foregroundStyle(theme.ink3)
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(theme.surface)
        .clipShape(RoundedRectangle(cornerRadius: 14))
        .overlay(RoundedRectangle(cornerRadius: 14).stroke(theme.line, lineWidth: 1))
    }

    private func sourceRow(_ source: SourceStatistics) -> some View {
        // Same selection treatment as the work and author lists: accent-soft
        // fill with a 3pt accent bar on the leading edge.
        let selected = model.statistics.selectedSource == source.source
        return Button {
            model.statistics.selectedSource = source.source
        } label: {
            HStack(spacing: 12) {
                Text(source.name)
                    .font(Font(MacFont.ui(14.5, weight: .semibold)))
                    .foregroundStyle(source.works == 0 ? theme.ink3 : theme.ink)
                    .multilineTextAlignment(.leading)
                    .fixedSize(horizontal: false, vertical: true)
                Spacer(minLength: 8)
                Text(source.works == 1 ? "1 work" : "\(source.works.formatted()) works")
                    .font(Font(MacFont.ui(12.5, weight: .medium)))
                    .monospacedDigit()
                    .foregroundStyle(theme.ink3)
                    .fixedSize()
                Image(systemName: "chevron.right")
                    .font(.system(size: 11, weight: .semibold))
                    .foregroundStyle(theme.ink3)
            }
            .padding(.init(top: 13, leading: 16, bottom: 13, trailing: 16))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .background(selected ? theme.accentSoft : .clear)
        .overlay(alignment: .leading) {
            if selected { theme.accent.frame(width: 3) }
        }
        .overlay(alignment: .bottom) { theme.line.frame(height: 1) }
    }
}
