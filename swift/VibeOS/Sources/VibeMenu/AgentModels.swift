import Foundation
import VibeRPC

/// The models of an agent's own list with `query` in their id, name or description, in
/// the agent's order (PRD: Profiles). None of it stops anything being saved: the agent
/// has the last word, and may know what it doesn't list.
public func agentModels(matching query: String, in models: [AgentModel]) -> [AgentModel] {
    let words = query.trimmingCharacters(in: .whitespaces).lowercased()
    guard !words.isEmpty else { return models }
    return models.filter { model in
        model.id.lowercased().contains(words)
            || (model.name?.lowercased().contains(words) ?? false)
            || (model.description?.lowercased().contains(words) ?? false)
    }
}

/// Whether the list has `text` as a model's id, as typed.
public func isListedAgentModel(_ text: String, in models: [AgentModel]) -> Bool {
    let id = text.trimmingCharacters(in: .whitespaces)
    return models.contains { $0.id == id }
}
