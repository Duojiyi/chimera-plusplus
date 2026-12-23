import type { UsageData } from "@/types";

/** Keep key spending visibly distinct from the remaining account balance. */
export function providerBalanceDisplay(data?: UsageData) {
  const label = "线路余额";
  if (!data) return { label, value: "暂无余额数据" };
  const unit = data.unit ?? "";
  if (data.planName === "OpenRouter Key") {
    if (data.remaining != null) {
      return { label: "Key 剩余额度", value: `${data.remaining}${unit}` };
    }
    if (data.used != null) {
      return { label: "Key 累计用量", value: `${data.used}${unit}` };
    }
    return { label, value: "暂无余额数据" };
  }
  if (data.extra?.includes("account_balance_points=")) {
    const amount = Number(data.remaining ?? 0).toLocaleString("en-US", {
      minimumFractionDigits: 2,
      maximumFractionDigits: 2,
    });
    return { label, value: `${amount}${unit}` };
  }
  if (data.extra?.includes("unlimited_quota=true")) {
    return { label, value: "不限量" };
  }
  return { label, value: `${data.remaining ?? data.total ?? 0}${unit}` };
}
