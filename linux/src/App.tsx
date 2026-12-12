import { useState } from "react";

import { NoticeProvider, Toaster } from "@/components/notice";
import { Button } from "@/components/ui/button";
import InstancesPage from "@/pages/instances";
import ProxyPage from "@/pages/proxy";
import RuntimesPage from "@/pages/runtimes";
import SettingsPage from "@/pages/settings";

type TabId = "runtimes" | "instances" | "proxy" | "settings";

const TABS: { id: TabId; label: string }[] = [
  { id: "runtimes", label: "运行时" },
  { id: "instances", label: "实例" },
  { id: "proxy", label: "代理" },
  { id: "settings", label: "设置" },
];

export default function App() {
  const [activeTab, setActiveTab] = useState<TabId>("runtimes");

  return (
    <NoticeProvider>
      <div className="flex h-screen w-full overflow-hidden bg-background text-foreground">
        <nav className="flex w-48 shrink-0 flex-col gap-1 border-r border-border bg-surface-2 p-3">
          <div className="px-2 pb-3 text-lg font-semibold tracking-tight">YTray</div>
          {TABS.map((tab) => (
            <Button
              key={tab.id}
              type="button"
              variant={activeTab === tab.id ? "default" : "ghost"}
              className="justify-start"
              aria-current={activeTab === tab.id ? "page" : undefined}
              onClick={() => setActiveTab(tab.id)}
            >
              {tab.label}
            </Button>
          ))}
        </nav>

        <main className="min-w-0 flex-1 overflow-auto p-6">
          {activeTab === "runtimes" ? <RuntimesPage /> : null}
          {activeTab === "instances" ? <InstancesPage /> : null}
          {activeTab === "proxy" ? <ProxyPage /> : null}
          {activeTab === "settings" ? <SettingsPage /> : null}
        </main>
      </div>

      <Toaster />
    </NoticeProvider>
  );
}
