import SwiftUI

@main
struct KoppaApp: App {
    @AppStorage("server") private var server = "https://localhost:8443"
    /// Held in memory only; the owner pastes it once per launch.
    @State private var token = ""

    var body: some Scene {
        WindowGroup {
            if let base = URL(string: server), !token.isEmpty {
                TaskListView(client: APIClient(base: base, token: token))
            } else {
                ConnectView(server: server) { server = $0; token = $1 }
            }
        }
    }
}

struct ConnectView: View {
    @State var server: String
    @State private var token = ""
    let connect: (String, String) -> Void

    var body: some View {
        Form {
            TextField("Server", text: $server)
                .textInputAutocapitalization(.never)
                .keyboardType(.URL)
            SecureField("Owner token", text: $token)
            Button("Connect") { connect(server, token) }.disabled(token.isEmpty)
        }
    }
}
