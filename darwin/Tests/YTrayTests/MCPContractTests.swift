import XCTest
@testable import YTray

/// The MCP tool contract that macOS, Linux and Windows share.
///
/// `contracts/mcp-tools.json` was copied verbatim from the macOS sources, so
/// the macOS implementation is the reference behaviour of the contract. The
/// page endpoint is checked completely, the instance endpoint is checked as far
/// as the visibility of the macOS sources allows.
@MainActor
final class MCPContractTests: XCTestCase {
    // MARK: - The contract file

    /// The contract file of the repository.
    ///
    /// The path of this file is `darwin/Tests/YTrayTests/MCPContractTests.swift`,
    /// so the directory of the repository is three levels above the directory
    /// of the test. The lookup walks up until it finds the contract, so the
    /// test does not depend on the exact depth of the test bundle.
    private static func contractURL() throws -> URL {
        var directory = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
        for _ in 0..<8 {
            let candidate = directory.appendingPathComponent("contracts/mcp-tools.json")
            if FileManager.default.fileExists(atPath: candidate.path) { return candidate }
            directory.deleteLastPathComponent()
        }
        throw NSError(
            domain: "MCPContractTests",
            code: 1,
            userInfo: [NSLocalizedDescriptionKey: "contracts/mcp-tools.json was not found above the test file"]
        )
    }

    /// The parsed contract file.
    private func loadContract() throws -> [String: Any] {
        let url = try Self.contractURL()
        let data = try Data(contentsOf: url)
        let object = try JSONSerialization.jsonObject(with: data)
        return try XCTUnwrap(object as? [String: Any], "the contract file is not a json object")
    }

    /// The tools of one server of the contract file.
    private func contractTools(_ contract: [String: Any], server: String) throws -> [[String: Any]] {
        let servers = try XCTUnwrap(contract["servers"] as? [String: Any], "the contract has no servers")
        let definition = try XCTUnwrap(servers[server] as? [String: Any], "the contract has no \(server) server")
        return try XCTUnwrap(definition["tools"] as? [[String: Any]], "the \(server) server has no tools")
    }

    /// The names of the tools of one server of the contract file.
    private func contractToolNames(_ contract: [String: Any], server: String) throws -> [String] {
        try contractTools(contract, server: server).map { tool in
            tool["name"] as? String ?? ""
        }
    }

    /// The canonical json of a value, so two values can be compared without
    /// caring about the order of the keys of an object.
    private func canonicalJSON(_ value: Any?) -> String {
        guard let value else { return "<missing>" }
        guard JSONSerialization.isValidJSONObject(value) else { return String(describing: value) }
        guard let data = try? JSONSerialization.data(withJSONObject: value, options: [.sortedKeys]) else {
            return String(describing: value)
        }
        return String(decoding: data, as: UTF8.self)
    }

    // MARK: - The contract file itself

    func testContractDescribesBothServers() throws {
        let contract = try loadContract()
        XCTAssertEqual(contract["schemaVersion"] as? Int, 1)
        let servers = try XCTUnwrap(contract["servers"] as? [String: Any])
        let instance = try XCTUnwrap(servers["instance"] as? [String: Any])
        let page = try XCTUnwrap(servers["page"] as? [String: Any])
        XCTAssertEqual(instance["port"] as? Int, 19222)
        XCTAssertEqual(page["port"] as? Int, 51373)
        let instanceTools = try contractTools(contract, server: "instance")
        let pageTools = try contractTools(contract, server: "page")
        XCTAssertEqual(instanceTools.count, 5)
        XCTAssertEqual(pageTools.count, 4)
        for tool in instanceTools + pageTools {
            let name = tool["name"] as? String ?? "?"
            for key in ["name", "description", "inputSchema", "annotations"] {
                XCTAssertNotNil(tool[key], "the tool \(name) of the contract has no \(key)")
            }
        }
    }

    // MARK: - The instance server

    /// The instance server publishes the tools of the contract.
    ///
    /// The definitions of the tools of the instance server are private in
    /// `MCPServer.swift`, so only the names of the tools can be compared here.
    /// The descriptions, the schemas and the annotations of the instance tools
    /// are compared by the Linux integration test against the same contract
    /// file.
    func testInstanceServerPublishesTheContractToolNames() throws {
        let contract = try loadContract()
        let names = try contractToolNames(contract, server: "instance")
        XCTAssertEqual(MCPServer.toolNames, names)
    }

    // MARK: - The page server

    /// The page server publishes the tools of the contract.
    func testPageServerPublishesTheContractTools() throws {
        let contract = try loadContract()
        let expected = try contractTools(contract, server: "page")
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("ytray-mcp-contract-\(UUID().uuidString)", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: directory) }
        let store = InstanceStore(applicationDirectory: directory, discoverSystemBrowsers: false)
        let router = YTrayMCPRouter(store: store)
        let actual = router.toolDefinitions
        XCTAssertEqual(actual.count, expected.count)
        for (index, tool) in expected.enumerated() {
            guard index < actual.count else { break }
            let definition = actual[index]
            let name = tool["name"] as? String ?? "?"
            XCTAssertEqual(definition["name"] as? String, name, "the tool \(index) is not the tool \(name)")
            XCTAssertEqual(
                definition["description"] as? String,
                tool["description"] as? String,
                "the description of the \(name) tool drifted from the shared contract"
            )
            XCTAssertEqual(
                canonicalJSON(definition["inputSchema"]),
                canonicalJSON(tool["inputSchema"]),
                "the schema of the \(name) tool drifted from the shared contract"
            )
            XCTAssertEqual(
                canonicalJSON(definition["annotations"]),
                canonicalJSON(tool["annotations"]),
                "the annotations of the \(name) tool drifted from the shared contract"
            )
        }
    }
}
