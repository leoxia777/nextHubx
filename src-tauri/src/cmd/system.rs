use std::net::Ipv4Addr;
use std::sync::Arc;

use serde::Serialize;
use tauri_plugin_clash_verge_sysinfo::is_current_app_handle_admin;

use crate::config::Config;
use crate::core::handle::Handle;
use crate::core::{CoreManager, manager::RunningMode, service};

/// 获取当前内核运行模式
#[tauri::command]
pub async fn get_running_mode() -> Result<Arc<RunningMode>, String> {
    Ok(CoreManager::global().get_running_mode())
}

/// TUN 真实运行态(给 Home「TUN 校验 card」+ 后端周期通知用)。
///
/// 关键:`adapter_up` 是 **OS 实测**(存在一块 IPv4 落在 TUN 地址段的网卡,见 [`tun_adapter_up`]),
/// 区别于 `enabled_flag`(verge 里"想不想开 TUN")—— 专治"托盘打了 ✓ 却没真跑"的谎报态。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunRuntimeStatus {
    /// is_admin || helper 服务可用 —— TUN 能不能起来
    pub available_can_run: bool,
    /// verge.enable_tun_mode —— 用户/激活流程"想不想开"
    pub enabled_flag: bool,
    /// OS 实测:存在 TUN 网卡(IPv4 落在 TUN 地址段)
    pub adapter_up: bool,
    /// 综合判定:TUN 是否真的在跑(当前 = adapter_up)
    pub running: bool,
}

/// mihomo 缺省 fake-ip 段(没配 `dns.fake-ip-range` 时 TUN 地址也取自这里)。
const DEFAULT_FAKE_IP_NET: (Ipv4Addr, u8) = (Ipv4Addr::new(198, 18, 0, 0), 16);
/// mihomo 缺省 TUN 接口地址。
const DEFAULT_TUN_ADDR: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 1);

fn mask_v4(ip: Ipv4Addr, prefix_len: u8) -> Ipv4Addr {
    let mask = if prefix_len == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix_len.min(32)))
    };
    Ipv4Addr::from(u32::from(ip) & mask)
}

fn in_net_v4(ip: Ipv4Addr, (net, prefix_len): (Ipv4Addr, u8)) -> bool {
    mask_v4(ip, prefix_len) == mask_v4(net, prefix_len)
}

/// 由 `dns.fake-ip-range` 推出 mihomo 实际给 TUN 接口配的 IPv4 网段(返回 `(网络地址, 前缀)`)。
///
/// mihomo `config.go` `parseTun`:TUN 地址 = fake-ip-range 的**地址部分** + `/30`,fake-ip-range
/// 缺省/非法时用 `198.18.0.1/30`;**`tun.inet4-address` 已被 mihomo 忽略**(RawTun 里该字段已注释掉)。
/// 所以订阅下发 `fake-ip-range: 28.0.0.1/8` 时 TUN 网卡是 `28.0.0.1`,不是 198.18 ——
/// v0.5.11 起 DNS 一律用订阅下发的(28.0.0.1/8),只认 198.18 的旧探针因此把真在跑的 TUN 误报成
/// 「已开启但未真正运行」(2026-12-07 客户 mac 截图)。
pub fn tun_v4_net(fake_ip_range: Option<&str>) -> (Ipv4Addr, u8) {
    let addr = fake_ip_range
        .and_then(|s| s.trim().split('/').next())
        .and_then(|a| a.parse::<Ipv4Addr>().ok())
        .unwrap_or(DEFAULT_TUN_ADDR);
    (mask_v4(addr, 30), 30)
}

/// 某 IPv4 是否是我们的 TUN 地址:落在实际生效的 TUN 网段内,或在 mihomo 缺省的 198.18.0.0/16
/// (兼容老内核 / 老配置;孤儿网卡误判由 `running = adapter_up && enabled_flag` 兜住)。
pub fn is_tun_ipv4(ip: Ipv4Addr, tun_net: (Ipv4Addr, u8)) -> bool {
    in_net_v4(ip, tun_net) || in_net_v4(ip, DEFAULT_FAKE_IP_NET)
}

/// 解析 `ifconfig` 输出,看是否有 `inet <TUN 地址>` 行(macOS 兜底用;其他平台只在单测里用)。
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn ifconfig_has_tun(text: &str, tun_net: (Ipv4Addr, u8)) -> bool {
    text.lines().any(|line| {
        line.trim_start()
            .strip_prefix("inet ")
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .is_some_and(|ip| is_tun_ipv4(ip, tun_net))
    })
}

/// 当前运行配置(真正下发给内核的那份)里的 `dns.fake-ip-range`。
pub async fn current_fake_ip_range() -> Option<String> {
    let runtime = Config::runtime().await;
    let latest = runtime.latest_arc();
    latest
        .config
        .as_ref()?
        .get("dns")?
        .get("fake-ip-range")?
        .as_str()
        .map(str::to_owned)
}

/// OS 实测 TUN 是否起来:枚举网卡,看是否有 IPv4 落在 TUN 地址段(由 `fake_ip_range` 推出,
/// 见 [`tun_v4_net`])。这正是手动 `ifconfig` / `ipconfig` 查 TUN 地址的程序化版本
/// (network-interface 跨平台,mac/win 同样有效)。
pub fn tun_adapter_up(fake_ip_range: Option<&str>) -> bool {
    use network_interface::{Addr, NetworkInterface, NetworkInterfaceConfig as _};

    let tun_net = tun_v4_net(fake_ip_range);

    if let Ok(interfaces) = NetworkInterface::show() {
        let found = interfaces.iter().any(|iface| {
            iface.addr.iter().any(|addr| match addr {
                Addr::V4(v4) => is_tun_ipv4(v4.ip, tun_net),
                _ => false,
            })
        });
        if found {
            return true;
        }
    }

    // macOS 兜底:`network-interface` crate 对 utun 这种点对点(POINTOPOINT)接口**漏报 inet 地址**
    // (实测 `utun7: inet 198.18.0.1` 存在,但 crate 枚举不到)→ 会把真在跑的 TUN 误判成「未运行」。
    // 直接读 `ifconfig` 找 TUN 地址兜一遍(= 手动 ifconfig 的程序化版)。
    #[cfg(target_os = "macos")]
    {
        if let Ok(out) = std::process::Command::new("/sbin/ifconfig").output()
            && let Ok(text) = String::from_utf8(out.stdout)
        {
            return ifconfig_has_tun(&text, tun_net);
        }
    }

    false
}

/// 计算 TUN 真态(命令与后端周期通知共用)。
pub async fn tun_runtime_status() -> TunRuntimeStatus {
    let is_admin = is_current_app_handle_admin(Handle::app_handle());
    let service_ok = service::is_service_available().await.is_ok();
    let enabled_flag = Config::verge().await.latest_arc().enable_tun_mode.unwrap_or(false);
    let adapter_up = tun_adapter_up(current_fake_ip_range().await.as_deref());
    TunRuntimeStatus {
        available_can_run: is_admin || service_ok,
        enabled_flag,
        adapter_up,
        // running = OS 实测网卡在 且 flag 为开:避免崩溃残留的孤儿 TUN 网卡(flag 已 reconcile 成 false)
        // 误判为「运行中」。flag 经后端 reconcile 权威化,可信。
        running: adapter_up && enabled_flag,
    }
}

/// 暴露给前端「TUN 校验 card」轮询。
#[tauri::command]
pub async fn get_tun_runtime_status() -> TunRuntimeStatus {
    tun_runtime_status().await
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn ip(s: &str) -> Ipv4Addr {
        s.parse().unwrap()
    }

    // 回归:2026-12-07 —— 订阅下发 fake-ip-range 28.0.0.1/8,mihomo 把 TUN 配成 28.0.0.1,
    // 旧探针只认 198.18 → 真在跑的 TUN 被误报「已开启但未真正运行」。
    #[test]
    fn tun_net_follows_subscription_fake_ip_range() {
        let net = tun_v4_net(Some("28.0.0.1/8"));
        assert_eq!(net, (ip("28.0.0.0"), 30));
        assert!(is_tun_ipv4(ip("28.0.0.1"), net));
        // 只认 /30,不把整个 28/8 都当 TUN
        assert!(!is_tun_ipv4(ip("28.0.0.5"), net));
        assert!(!is_tun_ipv4(ip("28.1.2.3"), net));
    }

    #[test]
    fn tun_net_defaults_to_198_18_when_missing_or_invalid() {
        for range in [None, Some(""), Some("abc"), Some("fdfe:dcba:9876::1/64")] {
            let net = tun_v4_net(range);
            assert_eq!(net, (ip("198.18.0.0"), 30), "range={range:?}");
            assert!(is_tun_ipv4(ip("198.18.0.1"), net));
        }
    }

    #[test]
    fn legacy_198_18_still_accepted() {
        // 老内核 / 老配置(DNS 覆写时代)的 198.18.0.1 仍判为 TUN
        assert!(is_tun_ipv4(ip("198.18.0.1"), tun_v4_net(Some("28.0.0.1/8"))));
        assert!(!is_tun_ipv4(ip("192.168.1.10"), tun_v4_net(Some("28.0.0.1/8"))));
        assert!(!is_tun_ipv4(ip("10.0.0.1"), tun_v4_net(None)));
    }

    #[test]
    fn ifconfig_parsing() {
        let net = tun_v4_net(Some("28.0.0.1/8"));
        let up = "en0: flags=8863<UP>\n\tinet 192.168.1.5 netmask 0xffffff00 broadcast 192.168.1.255\nutun7: flags=8051<UP,POINTOPOINT>\n\tinet 28.0.0.1 --> 28.0.0.1 netmask 0xfffffffc\n";
        assert!(ifconfig_has_tun(up, net));
        let down = "en0: flags=8863<UP>\n\tinet 192.168.1.5 netmask 0xffffff00\n\tinet6 fe80::1%en0 prefixlen 64\n";
        assert!(!ifconfig_has_tun(down, net));
    }
}
