using System;
using System.IO;
using System.Linq;
using System.Runtime.CompilerServices;
using Microsoft.VisualStudio.TestTools.UnitTesting;
using Newtonsoft.Json.Linq;
using YTray.Core;

namespace YTray.Tests
{
    /// <summary>
    /// The MCP tool contract that macOS, Linux and Windows share.
    ///
    /// <c>contracts/mcp-tools.json</c> was copied verbatim from the macOS
    /// sources, so the macOS implementation is the reference behaviour. Windows
    /// implements the instance endpoint only, so the tool names of that endpoint
    /// are compared here; the page endpoint on the port 51373 belongs to the
    /// macOS page service and is not served by the Windows server.
    /// </summary>
    [TestClass]
    public class MCPContractTests
    {
        [TestMethod]
        public void InstanceServerPublishesTheContractToolNames()
        {
            var names = ContractToolNames("instance");
            CollectionAssert.AreEqual(names, McpServer.ToolNames.ToArray());
        }

        [TestMethod]
        public void ContractDescribesBothServers()
        {
            var contract = LoadContract();
            Assert.AreEqual(1, (int)contract["schemaVersion"]!);
            var servers = (JObject)contract["servers"]!;
            Assert.AreEqual(19222, (int)servers["instance"]!["port"]!);
            // The page endpoint is not served on Windows; the contract still
            // describes it, because the file is shared with macOS and Linux.
            Assert.AreEqual(51373, (int)servers["page"]!["port"]!);
        }

        private static string[] ContractToolNames(string server)
        {
            var contract = LoadContract();
            var tools = (JArray)contract["servers"]![server]!["tools"]!;
            return tools.Select(tool => (string)tool["name"]!).ToArray();
        }

        private static JObject LoadContract()
        {
            return JObject.Parse(File.ReadAllText(ContractPath()));
        }

        /// <summary>
        /// The contract file of the repository, found by walking up from the
        /// directory of this test file.
        /// </summary>
        private static string ContractPath([CallerFilePath] string sourceFile = "")
        {
            var directory = new DirectoryInfo(Path.GetDirectoryName(Path.GetFullPath(sourceFile))!);
            while (directory != null)
            {
                var candidate = Path.Combine(directory.FullName, "contracts", "mcp-tools.json");
                if (File.Exists(candidate)) return candidate;
                directory = directory.Parent;
            }
            throw new FileNotFoundException("contracts/mcp-tools.json was not found above the test file");
        }
    }
}
