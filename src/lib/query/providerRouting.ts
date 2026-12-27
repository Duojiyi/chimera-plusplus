import type { QueryClient } from "@tanstack/react-query";
import type { AppId } from "@/lib/api/types";

/** Tray, profile and manual switches can all change the saved failover flag
 * and the shared listener. No client is mounted in the design preview. */
export function invalidateProviderRouting(
  client: QueryClient | undefined,
  app: AppId,
) {
  if (!client) return;
  for (const queryKey of [
    ["autoFailoverEnabled", app],
    ["appProxyConfig", app],
    ["proxyStatus"],
    ["proxyRunning"],
    ["proxyTakeoverStatus"],
    ["liveTakeoverActive"],
  ])
    void client.invalidateQueries({ queryKey });
}
