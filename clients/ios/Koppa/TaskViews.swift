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

    var body: some View {
        List {
            LabeledContent("Phase", value: task.phase ?? "unknown")
            LabeledContent("Attempt", value: "\(task.attempt ?? 0)")
            if let reason = task.reason { LabeledContent("Reason", value: reason) }
            Section("Acceptance") { ForEach(task.acceptance, id: \.self) { Text($0).font(.footnote.monospaced()) } }
        }
        .navigationTitle(task.objective)
        .refreshable { if let fresh = try? await client.task(task.id) { task = fresh } }
    }
}
