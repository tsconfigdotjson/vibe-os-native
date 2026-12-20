import Foundation
import Testing

@testable import VibeMenu
import VibeRPC

private let codexList = [
    AgentModel(id: "gpt-6.3-astra", name: "GPT-6.3-Astra", description: "Our most capable and intuitive model."),
    AgentModel(id: "gpt-6-luna", name: "GPT-6-Luna", description: "Fast and affordable model for easier tasks."),
    AgentModel(id: "gpt-5.5"),
]

@Test func searchingAnAgentsModelsLooksAtAllItSaysOfThem() {
    #expect(agentModels(matching: "", in: codexList).map(\.id) == ["gpt-6.3-astra", "gpt-6-luna", "gpt-5.5"])
    #expect(agentModels(matching: " LUNA ", in: codexList).map(\.id) == ["gpt-6-luna"])
    #expect(agentModels(matching: "affordable", in: codexList).map(\.id) == ["gpt-6-luna"])
    #expect(agentModels(matching: "gpt-", in: codexList).count == 3)
    #expect(agentModels(matching: "nothing like it", in: codexList).isEmpty)
}

@Test func aTypedModelIsListedOnlyByItsId() {
    #expect(isListedAgentModel(" gpt-5.5 ", in: codexList))
    #expect(!isListedAgentModel("GPT-6-Luna", in: codexList), "a name isn't what --model takes")
    #expect(!isListedAgentModel("", in: codexList))
    #expect(!isListedAgentModel("gpt-5.5", in: []))
}

@Test func theContractHasTheListAndItDecodes() throws {
    #expect(VibeRPC.methods.contains(AgentModelsGet.name))
    let said = #"""
        {"host": "local", "agent": "codex", "models": [{"id": "gpt-6-luna", "name": "GPT-6-Luna"}]}
        """#
    let list = try JSONDecoder().decode(AgentModels.self, from: Data(said.utf8))
    #expect(list.agent == .codex && list.models?.map(\.id) == ["gpt-6-luna"] && list.error == nil)
    let none = #"{"host": "local", "agent": "antigravity", "error": "Please sign in to view available models."}"#
    let empty = try JSONDecoder().decode(AgentModels.self, from: Data(none.utf8))
    #expect(empty.models == nil && empty.error != nil)
}
