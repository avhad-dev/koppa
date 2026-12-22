import SwiftUI

@main
struct KoppaApp: App {
    @State private var client: APIClient?

    var body: some Scene {
        WindowGroup {
            if let client {
                TaskListView(client: client)
            } else {
                ConnectView { client = $0 }
            }
        }
    }
}

/// The token is kept in memory only, so it is entered once per launch.
struct ConnectView: View {
    @AppStorage("server") private var server = "https://localhost:8443"
    @AppStorage("authority") private var authority = ""
    @State private var token = ""
    let connect: (APIClient) -> Void

    private var client: APIClient? {
        guard let base = URL(string: server), base.scheme == "https", !token.isEmpty,
              let trust = LocalTrust(pem: authority) else { return nil }
        let session = URLSession(configuration: .ephemeral, delegate: trust, delegateQueue: nil)
        return APIClient(base: base, token: token, session: session)
    }

    var body: some View {
        Form {
            TextField("Server", text: $server)
                .textInputAutocapitalization(.never)
                .keyboardType(.URL)
            SecureField("Owner token", text: $token)
            Section("Certificate authority (PEM)") {
                TextEditor(text: $authority).font(.footnote.monospaced()).frame(minHeight: 120)
            }
            Button("Connect") { client.map(connect) }.disabled(client == nil)
        }
    }
}
