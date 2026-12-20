import SwiftUI
import VibeMenu
import VibeRPC

/// A Codex or Antigravity profile's model (PRD: Profiles): the agent's own list on that
/// host, searchable, with its default first. Anything else that's safe to pass on can be
/// typed, as the agent may know what it doesn't list, and can always be when there's no
/// list to be had.
struct AgentModelPicker: View {
    @ObservedObject var model: MenuModel
    let host: String
    let kind: AgentKind
    /// What's saved, empty for the agent's default.
    let value: String
    /// Saves a model, empty for the agent's default; true if it took.
    let commit: (String) async -> Bool

    @State private var list: AgentModels?
    @State private var listError: String?
    @State private var loading = false
    @State private var open = false
    @State private var query = ""
    @State private var problem: String?

    private var models: [AgentModel] { list?.models ?? [] }
    private var defaultTitle: String { "\(kind.title)'s default" }

    var body: some View {
        VStack(alignment: .trailing, spacing: 4) {
            Button {
                query = ""
                problem = nil
                open = true
            } label: {
                HStack(spacing: 6) {
                    Text(value.isEmpty ? defaultTitle : value)
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Spacer(minLength: 0)
                    Image(systemName: "chevron.up.chevron.down")
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                }
                .frame(width: 240)
            }
            .help("\(kind.title)'s own list of models. Type to search, or to use one it doesn't list.")
            .accessibilityLabel("Model")
            .accessibilityValue(value.isEmpty ? defaultTitle : value)
            .popover(isPresented: $open, arrowEdge: .bottom) { chooser }
            note
        }
        .task(id: "\(host)#\(kind.rawValue)#\(model.settingsRevision)") { await load() }
    }

    // MARK: Under the button

    /// What's worth saying of what's chosen, in words.
    @ViewBuilder private var note: some View {
        if loading && list == nil {
            Working(text: "Asking \(kind.title) for its models…")
        } else if let error = listError ?? list?.error {
            noteText("\(kind.title)'s list isn't here (\(sentence(error))). You can still type a model.")
        } else if !value.isEmpty && !models.isEmpty && !isListedAgentModel(value, in: models) {
            noteText("\(kind.title) doesn't list this. It'll try it, and say if it can't.")
        }
    }

    private func noteText(_ text: String) -> some View {
        Text(text)
            .font(.callout)
            .foregroundStyle(.secondary)
            .multilineTextAlignment(.trailing)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: 320, alignment: .trailing)
    }

    // MARK: The list

    private var chooser: some View {
        VStack(alignment: .leading, spacing: 8) {
            TextField("Search \(kind.title)'s models, or type one", text: $query)
                .textFieldStyle(.roundedBorder)
                .autocorrectionDisabled()
                .onSubmit { submit() }
                .onChange(of: query) { problem = nil }
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 2) {
                    if query.isEmpty { defaultRow }
                    ForEach(agentModels(matching: query, in: models), id: \.id) { row($0) }
                }
                .padding(.trailing, 8)
            }
            .frame(height: 300)
            if let problem {
                Text(problem)
                    .font(.callout)
                    .foregroundStyle(Palette.trouble)
                    .fixedSize(horizontal: false, vertical: true)
            } else if !trimmedQuery.isEmpty, !isListedAgentModel(trimmedQuery, in: models) {
                Button("Use “\(trimmedQuery)”") { submit() }
                    .help("\(kind.title) doesn't list this. It'll try it, and say if it can't.")
            }
        }
        .padding(12)
        .frame(width: 400)
    }

    private var trimmedQuery: String { query.trimmingCharacters(in: .whitespaces) }

    private var defaultRow: some View {
        Button { choose("") } label: {
            HStack {
                Text(defaultTitle)
                Spacer()
                if value.isEmpty { Image(systemName: "checkmark").foregroundStyle(Palette.signal) }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .padding(.vertical, 3)
        .help("What \(kind.title)'s own settings give")
    }

    private func row(_ listed: AgentModel) -> some View {
        Button { choose(listed.id) } label: {
            HStack(spacing: 8) {
                Text(listed.id).lineLimit(1).truncationMode(.middle)
                if let name = listed.name {
                    Text(name).font(.caption).foregroundStyle(.secondary).lineLimit(1)
                }
                Spacer(minLength: 0)
                if value == listed.id { Image(systemName: "checkmark").foregroundStyle(Palette.signal) }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .padding(.vertical, 2)
        .help(listed.description ?? listed.name ?? listed.id)
        .accessibilityLabel(listed.id)
    }

    // MARK: Choosing

    /// What was typed: one the agent lists goes as it is, and so does one it doesn't,
    /// if it's safe to pass on.
    private func submit() {
        let typed = trimmedQuery
        guard !typed.isEmpty else { return }
        if isListedAgentModel(typed, in: models) {
            choose(typed)
        } else if let why = agentModelProblem(typed) {
            problem = why
        } else {
            choose(typed)
        }
    }

    private func choose(_ chosen: String) {
        open = false
        guard chosen != value else { return }
        Task { _ = await commit(chosen) }
    }

    private func load() async {
        // Another agent's list, from before the profile's agent changed, isn't this one's.
        if list?.agent != kind { list = nil }
        loading = true
        defer { loading = false }
        do {
            // A Linux host is asked over SSH, and its agent may look its list up first.
            let now = try await model.call(
                AgentModelsGet.self, AgentModelsParams(host: host, agent: kind), timeout: 120)
            guard !Task.isCancelled else { return }
            list = now
            listError = nil
        } catch {
            guard !Task.isCancelled else { return }
            list = nil
            listError = describe(error)
        }
    }
}
