import Foundation

/// The Statistics screen's state. The figures themselves are calculated
/// and held by the core; this reads what the core holds when the screen
/// is shown and asks for a calculation only when there is nothing held or
/// the reader asks for a fresh one, relaying each step while it runs.
@Observable
@MainActor
final class StatisticsModel {
    /// The step a calculation is on: `step` of `total`, 1-based.
    struct Progress: Equatable {
        var step: Int
        var total: Int
        var label: String
    }

    let appState: AppState

    private(set) var statistics: LibraryStatistics?
    /// Set for as long as a calculation runs.
    private(set) var progress: Progress?
    /// The one source whose details are shown, by source id.
    var selectedSource: String?

    init(appState: AppState) {
        self.appState = appState
    }

    var isCalculating: Bool { progress != nil }

    var selected: SourceStatistics? {
        guard let selectedSource else { return nil }
        return statistics?.sources.first { $0.source == selectedSource }
    }

    /// When the held figures were calculated: the time alone for today,
    /// with the date otherwise.
    var calculatedLabel: String? {
        guard let statistics, let date = DBTimestamp.date(statistics.calculatedAt) else { return nil }
        let today = Calendar.current.isDateInToday(date)
        return date.formatted(date: today ? .omitted : .abbreviated, time: .shortened)
    }

    /// The screen is being shown: use what the core holds, and calculate
    /// only when it holds nothing (first visit, or a different library).
    func show() {
        guard !isCalculating else { return }
        guard let app = appState.bridge.coreApp else { return }
        if let held = app.libraryStatistics() {
            if statistics != held { statistics = held }
        } else {
            calculate()
        }
    }

    /// The reader asked for fresh figures.
    func refresh() {
        calculate()
    }

    private func calculate() {
        guard !isCalculating, let app = appState.bridge.coreApp else { return }
        progress = Progress(step: 0, total: 0, label: "Starting")
        let reporter = StatisticsReporter { [weak self] step, total, label in
            Task { @MainActor in
                self?.report(Progress(step: Int(step), total: Int(total), label: label))
            }
        }
        Task {
            let calculated = await Task.detached {
                app.calculateLibraryStatistics(progress: reporter)
            }.value
            statistics = calculated
            progress = nil
            if let selectedSource, !calculated.sources.contains(where: { $0.source == selectedSource }) {
                self.selectedSource = nil
            }
        }
    }

    /// Steps arrive from the calculating thread by way of the main queue;
    /// one that lands late (after the result, or behind a later step) is
    /// dropped.
    private func report(_ next: Progress) {
        guard let current = progress, next.step > current.step else { return }
        progress = next
    }
}

/// Hands the core's step reports to a closure.
private final class StatisticsReporter: StatisticsProgress, Sendable {
    private let onStep: @Sendable (UInt32, UInt32, String) -> Void

    init(onStep: @escaping @Sendable (UInt32, UInt32, String) -> Void) {
        self.onStep = onStep
    }

    func step(step: UInt32, total: UInt32, label: String) {
        onStep(step, total, label)
    }
}
