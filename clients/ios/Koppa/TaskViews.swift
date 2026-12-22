import SwiftUI

struct TaskListView: View {
    let client: APIClient
    @State private var tasks: [KoppaTask] = []
    @State private var failure: String?

    var body: some View {
        NavigationStack {
            List(tasks) { task in
                NavigationLink(value: task) {
                    LabeledContent(task.objective, value: task.phase ?? "unknown")
                }
            }
            .overlay { if let failure { ContentUnavailableView("Cannot load tasks", systemImage: "wifi.slash", description: Text(failure)) } }
            .navigationTitle("Koppa")
            .navigationDestination(for: KoppaTask.self) { TaskDetailView(client: client, task: $0) }
            .refreshable { await load() }
            .task { await load() }
        }
    }

    private func load() async {
        do {
            tasks = try await client.tasks()
            failure = nil
        } catch {
            failure = String(describing: error)
        }
    }
}

struct TaskDetailView: View {
    let client: APIClient
    @State var task: KoppaTask
    @State private var events: [TaskEvent] = []
    @State private var failure: String?

    private var ended: Bool { ["succeeded", "failed", "cancelled"].contains(task.phase) }

    var body: some View {
        List {
            LabeledContent("Phase", value: task.phase ?? "unknown")
            LabeledContent("Attempt", value: "\(task.attempt ?? 0)")
            if let reason = task.reason { LabeledContent("Reason", value: reason) }
            if let failure { Text(failure).foregroundStyle(.red) }
            if !ended {
                Section {
                    Button("Resume") { act("resume") }
                    Button("Cancel task", role: .destructive) { act("cancel") }
                }
            }
            Section("Acceptance") {
                ForEach(task.acceptance, id: \.self) { Text($0).font(.footnote.monospaced()) }
            }
            Section("Events") {
                ForEach(events) { LabeledContent($0.kind, value: $0.phase ?? "") }
            }
        }
        .navigationTitle(task.objective)
        .task { await follow() }
    }

    private func act(_ action: String) {
        Task {
            do {
                task = try await client.act(action, on: task.id)
                failure = nil
            } catch {
                failure = String(describing: error)
            }
        }
    }

    /// The stream ends with the task. After a lost connection, continue from
    /// the last event received.
    private func follow() async {
        while !Task.isCancelled {
            do {
                for try await event in client.events(task.id, after: events.last?.seq ?? 0) {
                    events.append(event)
                    task = try await client.task(task.id)
                }
                return
            } catch {
                failure = String(describing: error)
                try? await Task.sleep(for: .seconds(2))
            }
        }
    }
}
