# Kova options reference

This page lists what you can see and change in Kova, page by page, in the order of the sidebar: Dashboard, Proxies, Profiles, Connections, Rules, Site check, Logs, Settings. After that come the tray, the Windows service and a few features that cut across pages.

Marks used below:

- **Default** is the value on a new install.
- **Desktop only** and **Android only** are platform limits. Where nothing is said, the option exists everywhere.
- **Reconnect**: Kova restarts a running connection by itself when the change needs it. You do not need to do anything.
- **(new in 0.3.0)** means the feature is not in a released version yet.

Names in bold are the exact texts in the app. Language is English here; the app can also show Russian, Persian and Chinese.

## Window and title bar

- **Edit layout** (pencil in the title bar): starts layout editing. See "Layout presets and Edit layout" under Dashboard.
- **Donate**: opens the support dialog. Support is voluntary.
- **FAQ** (question-mark icon in the title bar): opens the FAQ page in your browser.
- **Theme** (moon icon): opens the theme picker (see Settings, App).
- **Close to tray** (the close button, desktop only): hides the window. Kova keeps running. Use **Quit Kova** to end it.
- The window opens at the size and place you left it, or maximized (desktop only). A place that is no longer on any screen is not used.
- **Menu** (Android phone): opens the sidebar.

The bar at the bottom (desktop) shows six items: connection state, **Port**, capture (TUN, System proxy, or "Proxy port only"), routing mode, download speed and upload speed. You can hide each one while editing the layout.

## Dashboard

The first page. It is made of cards you can reorder and hide. A banner above the cards warns when the active subscription has expired, ends in 3 days or less, or has used 90 percent of its traffic, and shows an announcement from the provider if the subscription carries one.

### What's wrong?

Button at the top right (an icon on a phone). It checks the connection step by step: a profile exists, the cores are installed, the network works without Kova, Kova is connected, the server answers, names resolve, sites open through Kova, apps are sent through Kova, and what address sites see. Each failed step has a button that fixes it where possible (add a profile, open Settings, connect, choose a server, use Rule mode, turn on System proxy, turn on IPv6).

- **Copy report** puts a text report on the clipboard. See the FAQ for what is in it.
- **Check again** repeats the checks.
- Uses `ya.ru` to see whether the network itself works.

On Windows, with both TUN and Fake-IP active, Kova warns about qBittorrent only when its saved settings explicitly bind to a physical adapter or one of its IP addresses and live UDP sockets confirm the binding. The warning names the adapter and explains how to let qBittorrent use the tunnel.

### Connect and status

- The big power button connects and disconnects. It is disabled until a profile exists.
- **Status** shows **Disconnected**, **Connecting...**, **Switching...**, **Protected** or **Proxy only**. **Proxy only** means Kova runs but nothing captures your apps (no System proxy and no TUN). Apps then use Kova only if you point them at the proxy port by hand.
- After a disconnect with **Keep direct connections alive after disconnecting** on, the card shows **Disconnecting** with the number of direct connections still open. **Disconnect now** stops everything at once; the power button connects again.
- The route line shows the chain of groups ending at the server in use, with its protocol and transport.
- Chips show the core in use (**Mihomo**, **Xray** or "Mihomo + Xray bridge"), **Anti-DPI** when it is active, and how long you have been connected.
- Warnings appear as chips: a core warning, "Apps aren't routed yet", and "n nodes skipped" when servers in the profile could not be used.
- Before you have a profile, the card shows a short guide. **Where are you?** offers **Russia**, **Iran**, **China** or **Elsewhere**. It switches the matching local-sites preset (see Rules). **Add profile** opens the import dialog.
- **Capture traffic** (desktop only), two switches:
  - **System proxy** (default on): sets the Windows, macOS or Linux system proxy to Kova's port. Covers browsers and most apps. Kova puts the previous proxy back when you disconnect or quit, and after a crash.
  - **TUN mode** (default off): captures all apps, games and UDP. Needs the Kova service on Windows (see TUN mode). Reconnect.
- On Android there is no choice: the VPN captures traffic. See Settings, VPN (Android).

### Exit point

Shows the public IP address, location and network that sites see, whether it is measured through the proxy or without it, the latency to the server in use, and the DNS mode (**Fake-IP** or **Redir-host**) with the first resolver.

- **Check again** repeats the lookup. **Copy IP** copies the address.
- Uses `ipwho.is` (or `ipinfo.io`).

### Connection quality

**Check quality** sends one connection to the latency test address and then ten requests over it. It shows **Latency** (median and range), **Jitter**, **Loss** and **Connecting** time. Results are cleared when you connect or disconnect.

### Traffic

A live chart of download and upload speed.

### Quick switch

A short list for choosing a server without leaving the Dashboard: the groups of the main group (up to 6), then your starred servers (a small star marks them), then the fastest servers that have been tested, up to five servers in all. With more than five starred servers only starred ones are listed, up to eight.

- **Test latency** runs the latency test. Starred servers are listed before any test and stay on top; they are dimmed until they have a result, and a starred server that did not answer stays dimmed. Other servers appear only once tested, because nothing is guessed. The hint to run a test shows while no server has been tested.
- Stars are set in the server window or on **Proxies**; the card follows them at once.
- The row you click is selected only if the main group is a select group. If the group is **Fastest server** or **Failover** (an automatic group), the card says it chooses by itself.
- **All servers** opens the server window (the full list with search, **Sort** and **Favorites**; **Manage in Proxies** leads to the Proxies page). The window remembers the **Sort** choice and the **Favorites** filter for next time, separately from the Proxies page; the search text is not kept.

### Session numbers

Three tiles: bytes downloaded and uploaded this session, **Connections** open now, and **Core memory** (Mihomo only; Xray does not report it).

### More details

A divider card. Cards below it stay behind the button **Exit point, traffic and more** (**Fewer details** closes them again).

### Routing mode and core

Hidden in the **Standard** layout on desktop and phone; shown in **Everything**.

- **Routing mode**, default **Rule**:
  - **Rule**: your rules, presets and the profile's rules decide for each site.
  - **Global**: everything goes through the proxy; rules are skipped.
  - **Direct**: everything goes direct; rules are skipped, no server is used. Switching to it ends only the connections that go through a server; direct ones stay open (on Android a mode change restarts the core and ends every connection). Switching to **Rule** or **Global** ends every open connection.
  - Reconnect.
- **Core** (needs a profile): **Automatic**, **Mihomo** or **Xray**. Same as **Run on core** in Profiles. It changes the core of the active profile. On Android **Xray** is not offered unless the profile already uses it, because the VPN needs Mihomo in front.

### Layout presets and Edit layout

Also under Settings, App, **Layout**. Three presets:

| Preset | Tabs | Dashboard cards |
|---|---|---|
| **Standard** (default) | all | everything except **Routing mode and core** |
| **Simple** | Proxies and Profiles only (plus Dashboard and Settings) | Connect and status, Exit point and Quick switch. The status bar hides **Port** and routing mode; the Proxies list hides the "which cores" line |
| **Everything** | all | all cards |

**Edit layout** lets you drag the handle to move a tab or card and press the eye to show or hide it. This also works for the bottom status bar items and, for tabs, in the sidebar. **Connect and status** and the **More details** divider cannot be hidden. Dashboard and Settings always stay. Changes save as you go; **Done** ends editing.

Phones and computers keep separate layouts. A hidden tab still opens from links. Layouts are included in backups and theme files.

## Proxies

Lists the groups and servers of the active profile.

- The header shows the number of groups and nodes.
- **Search nodes, countries, protocols** filters the list by name, protocol, transport, server address or country code.
- **Sort**: **Profile order** (default), **Sort by latency**, **Sort by name**. Starred servers always come first in every order. The choice is remembered.
- **Favorites** (new in 0.3.0): shows only starred servers. Press the star on a server to add or remove it. Stars belong to the profile in use: the same name in another profile is another server. Stars are saved with the settings and included in backups.
- **View** menu (stored with the layout, per device):
  - **Compact rows**: one line per server. Turns the next four off visually.
  - **Protocol** (default on).
  - **Transport and security** (default on).
  - **Which cores run it** (default on): shows Mihomo and Xray dots and "via Xray bridge" when the server is bridged.
  - **Server address** (new in 0.3.0, default off): shows `host:port` on each server.
- **Test latency**: tests every server of the selected group, through each server, using the **Latency test address** from Settings, Servers.
- **Speed test** compares download speeds (Mbit/s) even when latency is similar. Choose 1–10 saved servers from the active profile or **All profiles**, check the estimated data use and press **Start test**. Kova downloads from `speed.cloudflare.com` through each server in turn (up to 10 MB and 8 seconds per download, up to 100 MB total plus protocol overhead). Click **Speed** to sort. **Cancel** keeps completed results visible. As with **Check connection**, testing is unavailable while TUN is active, **Anti-DPI** is on or **Kill switch** protects the connection.
- **Groups** on the left (or the top on a narrow screen). Each shows its type chip and the server it ends on. Choosing another server ends only the connections that go through that group; connections that go direct stay open (with the Xray core a switch restarts it and ends every connection).
  - **select**: you choose the member. Click a server to pin it.
  - **url-test** (shown as **Fastest server**): re-tests every few minutes and moves to the fastest member. See **Switch to a faster server**.
  - **fallback** (**Failover**): uses the first member that passes health checks.
  - **load-balance**: spreads connections across members.
  - **relay**: a chain.
  - Automatic groups are marked **Automatic**. Clicking a server in them only shows a note.
  - The **GLOBAL** group is listed only in Global mode.
- Each real server has two buttons beside it: the star (**Add to favorites**) and the eye (**Show configuration**, new in 0.3.0).
- **Show configuration** opens a read-only view of the server: protocol, server, port, transport, TLS or Reality settings, flow, and so on, plus a **Raw configuration** section and **Copy share link** when a link exists. Secrets (passwords, UUIDs, keys) are hidden until you press the eye on that row. Anyone who sees them can use the server.
- **Check connection** in **Show configuration** downloads up to 32 KiB from `speed.cloudflare.com` through the selected server. Kova checks the server configuration separately for this download and for **Test UDP**. If the download is unsupported, **Connection check unavailable** replaces the button.
- **Speed test** excludes groups, hidden servers and servers with reserved or duplicate names. Like **Check connection** and **Test UDP**, it requires a saved server that Kova can run on its own. These tests are unavailable for Mieru, Sudoku, NaiveProxy and servers supplied only by a Clash proxy provider. These servers may still work in a normal connection.
- A server with no latency shows no number. See the FAQ.

### Test UDP

Requires Kova 0.7.0 or later. In **Proxies**, open **Show configuration** (the eye) for an individual server and press **Test UDP**.

- Kova runs a temporary test through the server shown in the dialog. It leaves your current connection and server selection alone. The test never switches servers or uses a direct route.
- The test sends up to 10 STUN requests to `stun.cloudflare.com:3478`. At least one valid reply means **UDP test passed**. The result shows **Replies**, **Median latency** for the replies and **Packet loss**. A request counts as lost after 2 seconds. **No UDP reply** can also mean the test endpoint or the path to it was unavailable. A pass measures only this endpoint at the time of the test. Games, calls and other UDP services may take different paths.
- You can test on desktop and Android, including while disconnected. On desktop, the test is unavailable while TUN is starting or active, or while **Keep direct connections alive after disconnecting** is holding connections open. The test is unavailable while **Kill switch** protects a connection or while **Anti-DPI** is enabled. It needs a compatible installed Mihomo or Xray core and a server configuration that can run on its own. If Kova cannot run the UDP test for this configuration, it shows **UDP test unsupported**.

## Profiles

A profile is one source of servers: a subscription address or a local config.

### Add profile

The dialog has tabs:

- **Link**: paste a subscription address (`http://` or `https://`) or share links, one per line.
- **Clipboard**: Kova reads the clipboard and tells you what it found. **Check again** reloads it.
- **QR code** (Android phone only): scans a code with the camera.
- **File** (desktop only): `.yaml`, `.yml`, `.json`, `.txt` or `.conf`; the file must be a regular local file of at most 8 MB.
- **Another device**: shows a QR code and an address on your local network. A phone on the same Wi-Fi opens the page, pastes the subscription, and Kova adds it. The page works once and for 10 minutes. It is the default tab on Android TV.
- **Name** (optional): taken from the subscription if empty.

It understands Clash/Mihomo YAML, sing-box JSON, Xray JSON, WireGuard `.conf`, base64 subscriptions, and share links of `vless`, `vmess`, `trojan`, `ss`, `hysteria2` (`hy2`), `tuic`, `mierus`, `sudoku`, `tt://?`, `masque`, `wireguard`, `anytls`, `socks` and `naive+https`. Kova also opens `kova://` links, which fill in this dialog; you still press **Import**.

Mieru import supports only simple `mierus://` links for Mihomo. Include a username, password and `profile`. Kova pairs each `port` with the `protocol` in the same position and creates one server per pair. For example, `port=443&port=8000-8010&protocol=TCP&protocol=UDP` creates two servers, one using TCP on port 443 and one using UDP on ports 8000–8010. Kova allows up to 64 port/transport pairs per link and 65,535 ports across all Mieru links in one import. Each port in a range counts separately, and repeated ports count again. Kova skips the entire link if adding it would exceed either limit. Omit `mtu` or set it to `0` or `1400`. Other MTU values and full `mieru://` links are unsupported.

Kova imports Sudoku short links (`sudoku://`) only for Mihomo. Full Sudoku client configurations are unsupported. The part after `sudoku://` is JSON encoded as Base64URL without padding. It must include the host (`h`), numeric port (`p`) and shared key (`k`). The name (`n`) is optional. Kova ignores the local proxy port (`m`).

- The cipher (`e`) can be `aes-128-gcm`, `chacha20-poly1305` or `none`. If `e` is omitted, empty (`""`) or set to `none`, Sudoku’s own encryption (AEAD) is disabled. HTTPS traffic stays encrypted.
- Kova preserves the table mode (`a`), custom table (`t`) or rotating tables (`ts`) and HTTP masking settings.
- Kova enables UDP and sets padding to 5–15. It turns on `enable-pure-downlink` unless the link enables packed downlink (`x`).
- Each encoded payload can be up to 16 KiB, and each rotation can include up to 16 custom tables. All Sudoku links in one import can use up to 256 tables in total. Each server without rotation counts as one table. Kova skips the entire link if adding it would exceed any limit.

Kova imports static TrustTunnel links only for Mihomo. Use `tt://?` followed by tag-length-value (TLV) records encoded as unpadded Base64URL. Versions 0 (including an omitted version), 1 and 2 require a hostname, a username, a password and at least one `address:port` for import. The password may contain a colon (`:`). The username must not contain one. Kova creates a separate server for each address.

- **One-time import.** If the link also contains a subscription URL, Kova checks that it starts with `https://`, imports the static details and warns that it ignored the subscription. A subscription URL alone is insufficient. Kova never fetches or refreshes the subscription or sends its URL to the core. The original encoded `tt://?` link, including the embedded URL, remains in the profile editor and backups. The profile’s **Share** button removes the embedded URL from both the QR code and the text copied to the clipboard.
- UDP is enabled. HTTP/2 is the default. HTTP/3 uses native QUIC TLS (`quic: true`) with no guarantee of a particular TLS fingerprint. Kova keeps its DNS and IPv6 settings.
- Kova fully verifies the certificate against the original hostname (`name-cert-verify`). A custom SNI changes only the name sent in the TLS ClientHello.
- Kova rejects links that disable verification, embed a certificate chain, enable `anti_dpi`, specify `client_random_prefix` or `client_random_auth_key`, or select a TLS profile other than the default (`0`, Chrome). These restrictions apply to share links. Native Clash/Mihomo YAML is handled separately.
- Each link can contain up to 16 KiB of encoded data and 64 addresses. The estimated size of the resulting server entries is limited to 128 KiB per link and 4 MiB across all TrustTunnel entries in one import.

Kova imports `masque://` links into Xray and uses a local bridge when needed. Native Clash MASQUE entries stay on Mihomo. Specify the server and port. Both `type` and `security` are optional. If present, they must be `type=masque` and `security=tls` respectively. Use `alpn=h2` or `alpn=h3` (default). The server name defaults to the server address unless you set `sni`. Kova preserves `host` and `path`, decodes percent escapes once and keeps literal `+` signs.

- **3x-ui.** For an Xray HTTP/2 server, use `alpn=h2`. Leave the user information empty. Set `headers` to a percent-encoded JSON object with exactly one field, `Authorization`. Use `Basic`, a space and the Base64 encoding of `user:pass` as its value.
- **WARP.** Omit `headers`. Supply both ECDSA P-256 keys as DER in standard Base64. Percent-encode the private key (SEC1 or PKCS#8) before `@` and put the public key (PKIX SPKI) in `publickey`. Set `address` to one or more comma-separated `IP[/prefix]` values, at most one per IP family. Kova never generates keys or addresses. WARP requires a server that supports `cf-connect-ip`.

Both modes accept up to 16 comma-separated IP addresses in the optional `dns` field. Kova rejects unsupported fields, TLS overrides, extra headers and mixed authentication methods. Each link is limited to 16 KiB after `masque://`. The estimated total size of MASQUE entries per import cannot exceed 4 MiB.

A subscription must be at most 20 MB. When it comes from a link, Kova takes the name and update interval from the provider if given (default 12 hours).

If a local config adds certificate authorities, Kova shows how many and asks whether to trust them for connections made by the proxy core. Choose **Import without authorities** to leave them out or **Trust and import** to use them. Kova leaves out extra authorities from remote subscriptions. If an existing Xray profile relies on extra certificates, reimport the config, choose **Trust and import** to approve its supported inline certificates, then select the new profile. Kova reports unsupported Xray certificate settings during local import. Existing local Clash profiles running on Mihomo can still use the authorities already in their configs.

### Profile list

- **Update all** (shown when a subscription exists): updates every subscription.
- **All profiles** (shown with two or more profiles): the combined list. The radio button next to a profile makes it the one **In use**.
- Each row shows the kind (**Subscription** or **Local**), format, node count, last update, and a traffic bar when the provider reports usage. A chip warns when it expires in 14 days or less.

### A profile's settings

- **Name**.
- **Subscription URL** is the primary address. Under **Backup URLs**, add up to three distinct alternatives and press **Save**. If the primary URL uses HTTPS, all backups must use HTTPS. Each update starts with the primary URL. If it fails or returns an unusable subscription, Kova tries the backups in order. If all fail, the saved profile stays intact.
  - Kova sends extra headers, the custom **User-Agent** and the device ID only when the scheme, host and port match the primary URL. If you change the scheme, host or port of the primary URL, Kova warns you that saving will clear any extra headers and custom **User-Agent**. Changes to the path, query or backup URLs alone preserve these settings.
- **Run on core** (default **Automatic**): **Automatic** runs Mihomo and bridges nodes only Xray supports (such as XHTTP) through a local Xray. **Mihomo only** and **Xray only** pin it. Xray only has no live connections list and no TUN. On Android **Xray only** is hidden unless already set.
- **Auto-update** (subscriptions; default 12 hours, or the provider's value): **Off**, every 1, 3, 6, 12 or 24 hours, every 2 days, every 3 days. An update changes a running connection only when something the connection uses has changed: servers, rules, groups, other settings in the config, or a provider's server list. Changes to servers, rules and groups are loaded into the running core: connections through a server that was removed or changed are closed, as are those through a group that was removed or may now choose otherwise, direct ones too (Mihomo also closes those through any proxy provider's servers), and when the rules changed, so are the open connections, direct ones too, that the new rules would route otherwise (see Rules, Apply bar). The other connections stay open. The connection restarts, ending every open connection, when other settings in the config changed, when a server run by the Xray or Shoes helper changed, on Android, with the Xray core in front, or when loading fails. With TUN on a computer, or with more than 64 proxy providers, Kova cannot compare the providers' server lists, so every update of a profile that uses proxy providers reconnects. **Update now** and **Update all** work the same way. After a failed update, automatic updating waits 15 minutes, then twice as long after each further failure, up to 6 hours or the update interval if that is shorter. Pressing **Connect** or editing the profile starts the wait over.
- **Update through the proxy** (subscriptions; default on): fetches the subscription through Kova when Kova is connected. It helps when the provider's site is blocked. Used only while connected. If one way fails, Kova tries the other.
- **User-Agent** (subscriptions; default empty, meaning `clash.meta`): providers pick the output format from it. The default asks for a Clash/Mihomo config. An Xray app's name such as `v2rayNG/1.10.0` often returns Xray JSON. The list suggests `v2rayNG/1.10.0`, `Happ/3.0.0`, `sing-box/1.12.0` and `clash.meta`.
- **Extra headers** can contain access keys. Add them only at the provider’s request, one `Name: value` per line. Kova stores them encrypted.
- **From the provider**: an announcement the provider sent.
- A **n entries skipped or changed** note lists server entries Kova could not read or had to change.
- Buttons: **Use this profile**, **Update now**, **Copy URL**, **Share**, **Edit config**, **Provider** (opens the provider's page when it gave one), **Delete** (asks to confirm).
- **Share**: shows a QR code when the text is short enough (up to 2000 characters) and a copy button. Config files (Clash, sing-box, Xray) are shared as text only. **Warning:** anyone with the link can use the subscription and its traffic.
- **Edit config**: edits the raw config (`config.yaml`, `config.json`, `wireguard.conf` or `links.txt`). Kova validates it with Mihomo before saving. Ports, the controller and TUN are managed by Kova and override your values. For a subscription, the next update replaces your edits.

### All profiles (combined list)

Puts the servers of several profiles in one list with Kova's own groups and rules. Tick the profiles to include (at least one must stay). Clash profiles contribute only their servers. If two servers share a name, the profile name is added to the second. Choose it with **Use all profiles together**.

## Connections

**Live**, **Programs** and **History** are available on desktop and Android. **Live** and **Programs** need a running Mihomo connection. **History** also opens while disconnected or while another core is running.

- **Filter by host, app or rule** searches the table.
- **Show**: **All**, **Proxied**, **Direct**.
- **Pause** and **Resume** stop the refresh (every second).
- **Close all** closes every open connection.
- Columns: **Host**, **App**, **Rule**, **Route**, download, upload, **Total**, **Time**. The list is sorted by current speed.
- In **Live**, **Always send {host} direct** or **through the proxy** adds a destination rule at the top of your rules. It applies to matching traffic that reaches Kova in **Rule** mode. For an imported Clash profile, turn on **Apply to imported Clash profiles**. If rule edits are already pending, it waits for **Apply**. Otherwise Kova applies the rule and closes that connection. The x closes just that connection.

### Programs

Requires Kova 0.7.0 or later. **Programs** groups the filtered live connections by process name and shows each program’s open connection count, download and upload speeds, and total bytes across the connections shown.

- **Proxy**, **Direct** and **Block** stage a process-name rule at the top of **Your rules**, replacing existing process-name rules for that name. Press **Apply** to use it or **Discard** to drop the edit. The rule covers matching traffic that reaches Kova in **Rule** mode. With an imported Clash profile, turn on **Apply to imported Clash profiles**. Use **Live** to create a rule by destination.
- The close button ends all open connections Mihomo reports for that program, even ones hidden by filters. It makes no routing rule. For programs covered by Kova’s own Direct rule, **Proxy** and **Block** are disabled because that rule takes priority. **Unknown program** rows have no program actions. Android VPN uses no process lookup, so its traffic appears under **Unknown program**.

### Traffic history

Requires Kova 0.7.0 or later. In **Connections → History**, Kova shows download and upload totals for the last 30 days, grouped by UTC date and stored on this device.

- In **Daily usage**, choose a program to see its use by date. In **Programs**, choose a day to see its use by program. **Refresh** reloads the recorded totals. **Delete history** clears the local history after confirmation. Recording continues while Mihomo is running.
- The totals cover direct and proxied traffic handled by Mihomo. Polling can miss bytes from short connections or leave them unattributed. Unattributed bytes appear under **Unknown program**. Android VPN traffic also appears there because process lookup is off.
- When the active subscription reports a data limit and enough recent usage, Kova can estimate when the allowance will run out. The estimate uses the provider’s figures and is shown as a UTC date.

## Rules

The first matching rule decides where traffic goes. The order is: your rules, torrent clients, presets, the local network (direct), then everything else uses the **Proxy** group (or **DIRECT** with the **Only blocked sites through the proxy** preset). With Mihomo, Kova checks any built-in Direct rules for protected programs before your rules. **Global** and **Direct** modes skip rules.

**Apply bar.** Edits on this page and in **Route an app** wait. A bar appears with **Apply** and **Discard**. **Apply** applies everything at once. With Mihomo in front on a computer, the new rules are loaded into the running core without a restart, and new connections follow them. Open connections that the new rules would route otherwise are closed, direct ones too: those the final catch-all rule decided (whenever any rule changes), those whose rule was removed or now sends them elsewhere, and those that a rule now placed before theirs takes. Where Kova cannot tell whether such a rule covers a connection (a routing data list such as the ad block, a rule set), it closes the connection, unless that rule sends traffic the same way the connection already goes. The other open connections stay, for example a game that has its own app rule (connections through a proxy provider's servers are closed). On Android, with the Xray core, when smart routing turns on or off, or when the rules cannot be loaded this way, a running connection restarts once.

### Where does this go? (new in 0.6.0)

A box at the top of the page. Type a domain, an IP address or a program name and press **Check** or Enter (Escape clears the box). For a domain or address Kova shows the first rule that matches it, where that rule comes from (your own rules, your torrent clients choice, a preset, smart routing's learned list, Kova's built-in rules or the profile's own rules), and where the traffic goes now: direct, rejected or through the proxy, with the groups and the server.

- **Kova opens a connection to find out.** It does not match the rules itself: it connects to the address through its own proxy port (port 443 unless you give one, as in `example.org:80`), reads from Mihomo which rule took that connection, sends no data and closes it. The site, or your server, sees the connection. It stays out of the log, and smart routing learns nothing from it. If the destination can't be reached, the rule is shown all the same.
- The answer is for a TCP connection from this computer to the proxy port. A rule that names a program may send that program's connections another way. A bare IP address is checked without a site name, which a program's own connection may carry and be matched by.
- A bare IP address on port 80, 443 or 8080-8880 (any port with a profile that has sniffer settings of its own) can be asked about four times, then again after about ten minutes or a change of rules. As Kova sends nothing, Mihomo counts each question as a failed attempt to read a site name, and after a few more it would stop reading names from other programs' connections to that address for a while, so that their domain rules no longer applied.
- **A program name** (`steam.exe`, `firefox`): nothing is opened. Kova shows the first rule of the running config that names the program, by name or path. If an earlier rule matches the address a connection goes to, or no rule names the program, the address decides. Rule lists and name patterns are not searched. On Android rules on programs match nothing.
- A single word without a dot is read as a program name; to ask about a host of that name, add a port (`router:80`).
- It needs a connection with Mihomo in front, in **Rule** mode. In **Global** and **Direct** modes no rules are used, and with Xray in front the answer is not available. Changes that wait for **Apply** don't count.

### Routing presets

A grid of compact tiles, five presets side by side where the window is wide (fewer per row in a narrow one). A closed tile is one line: an arrow, the title and the switch at the end. The explanation of a tile is hidden by default; press its arrow (or the title) to show or hide it, and only that tile grows. Each tile remembers on this device whether it is open. The same arrows are on **Torrent clients**, **Apply to imported Clash profiles**, **Smart routing** and **Also correct the subscription's rules**. Warnings and notices stay visible under their tile or row even when it is closed.

Switches. **Default**: on a first start Kova turns on **Block ads and trackers** and, from the system language, the local preset: Russian gives **Direct for Russian sites**, Chinese **Direct for Chinese sites**, Persian **Direct for Iranian sites**. Elsewhere no local preset.

- **Only blocked sites through the proxy**: sites blocked in Russia use the proxy; everything else goes direct. Needs the Russia routing data (Settings, Routing data); until then the switch is disabled (its tooltip says why), and the link to Settings is inside the tile's description.
- **Direct for Russian sites**: `.ru`, `.xn--p1ai` (.rf), `.su`, Russian services and IP ranges skip the proxy.
- **Block ads and trackers**: rejects the `category-ads-all` list. Risk: a site may break if it depends on a blocked tracker.
- **Direct for Chinese sites**: `geosite:cn` and Chinese IP ranges go direct.
- **Direct for Iranian sites**: `.ir` domains and Iranian IP ranges go direct.

### Torrent clients (new in 0.3.0, desktop only)

A wider tile in the same grid (two columns where there is room), desktop only. Choose one on the title line: **Not set** (default), **Through the proxy**, **Direct**, **Block** (in a narrow window the choices move under the title). It matches programs by name (qBittorrent, uTorrent, BitTorrent, Transmission, Deluge, KTorrent, rTorrent, PicoTorrent, Tribler and others). It works only for programs whose traffic goes through Kova: with TUN, with the system proxy, or when the program is pointed at Kova's port. Warnings: for an imported Clash profile it needs **Apply to imported Clash profiles**; many providers forbid torrents, so **Through the proxy** can get your account blocked.

### Your rules

Shown **checked before presets**. Add a rule with **Match type**, **Value** and **Send to**, then **Add rule**. A new rule goes to the top.

Match types: **Domain and subdomains** (`example.org`), **Exact domain**, **Domain contains**, **Geosite list** (a list name such as `youtube`), **Country (GeoIP)** (a code such as `DE`), **IP range** (CIDR such as `203.0.113.0/24`) and **App (process name)** (`steam.exe`).

Targets: **Proxy (main group)**, **DIRECT**, **REJECT** (block), **Fastest in {country}** (one entry per country your servers are in) and any group of the profile.

Under **This server** in **Send to**, choose a server defined in the active profile. For servers supplied only through Clash `proxy-providers`, choose their group. If the selected server disappears, such as after a subscription update, the rule uses **Proxy** and its row names the missing server.

Reorder by dragging the grip or with the arrow keys; rules higher up win. The x deletes a rule.

**Search rules** also finds rules in folded groups. Use **Edit note and group** on a rule to add a local note or assign it to a named group. Click a group name to fold or expand it. Clear the search and expand all groups to reorder.

**Export rules…** saves the full ordered list as a Kova `.json` file, including targets, switches, notes and groups. **Import rules…** prepares the file’s list to replace yours. Press **Apply** to confirm the replacement.

Kova warns when it can determine that an earlier enabled domain or IP-range rule fully covers a later rule. The warning gives the earlier rule’s number.

**Switch and matches (new in 0.6.0).** Every rule has a switch. A rule that is switched off stays in the list and in backups, but is left out of the config for Mihomo and for Xray alike, so its traffic falls to the next rule; it stays off after a reconnect and after Kova restarts, and needs no routing data while it is off (it is checked again when switched on). Like other edits on this page the switch waits for **Apply**, then loads without a reconnect. The same switch is on each row of **Route an app**. While Kova is connected with Mihomo in front in **Rule** mode, the **Matches** column shows how many connections each of your rules took since you connected or the running configuration last changed (new rules, a subscription update or other changes loaded without a reconnect start the count again), or **no matches yet**. Kova asks Mihomo about every 5 seconds, and only while this page is open. The counts are not shown with Xray in front, in **Global** or **Direct** mode, or without a connection, nor when none of your rules is in the running configuration (a Clash profile gets them only with **Apply to imported Clash profiles** on); the switch works all the same. The connections Kova opens itself for **Where does this go?** are counted too.

- **ChatGPT, Claude, Gemini and other AI services through** a country: one click adds a Geosite rule for `category-ai-!cn` toward the fastest server of the chosen country. Shown while the rule does not exist.
- **Route an app...** (desktop only): lists programs using the network now, programs already routed, and other running programs; **Choose a program...** adds one from disk. Each row has **Proxy**, **Direct** and **Block**, and an x to remove. These rules go above all others. With the system proxy only programs that use it are affected; TUN covers every program. On Windows each row shows the program's icon when it has one; icons are cached in the `icons` folder of the data folder (up to 300 files), so a program that is not running now keeps its last icon.
- **Apply to imported Clash profiles** (default on): puts your rules and presets in front of an imported Clash profile's own rules. Off, a Clash profile keeps only its own rules.

### Smart routing (beta)

Switch, default off. Kova notices sites that fail on their usual path, checks them directly and through the proxy, and sends each the way that works. With TUN it also learns apps that connect by IP address. Learned sites are kept for 30 days. It works in **Rule** mode only. In TUN mode keep **Sniff domains** or **Fake-IP** on so Kova sees site names. With a Clash profile it also needs **Apply to imported Clash profiles**.

- **Also correct the subscription's rules** (Clash profiles; default off): also fixes sites the subscription's own rules send the wrong way. Your own rules and presets are never changed.
- **Send sites that refuse the proxy direct** (default off): lets Kova open such a site directly to test it. **Risk:** once sent direct the site sees your real address. With it off, Kova only moves blocked sites to the proxy.
- **Suggestions**: when a rule you chose on purpose sends a site somewhere it fails, Kova offers **Add exception** or **Dismiss**. A badge on the Rules tab counts waiting suggestions.
- **Learned** list: **Keep** turns a learned site into one of your rules for good; the x forgets it; **Forget all** clears the list.

## Site check

Checks whether sites can be reached with Kova and without it.

- **Add** a site of your own (**Your sites**); **Check all** tests every site, six at a time. Each site has a refresh button, and your own sites an x.
- Built-in groups: **Baseline**, **Video**, **Social**, **Messengers**, **AI**, **Other**.
- Results: **Reachable**, **Unblocked by Kova**, **Blocked**, **Region-locked** (the site refused access), **Unreachable**. Failures say what happened (timeout, name not resolved, connection reset, broken secure connection).
- When Kova is not connected only direct access is checked. With TUN on, "Without Kova" also goes through Kova and shows the same result.
- **Privacy check**: your address with and without Kova, whether DNS lookups are encrypted, IPv6 leaks, and whether all apps go through Kova. Uses `api.ipify.org`.
- **Speed test**: downloads a test file from Cloudflare for a few seconds, through Kova and without it. Uses `speed.cloudflare.com`.

## Logs

- Live lines from the core and from Kova, while connected. Only the current run is shown; the list keeps the newest lines.
- **Filter messages**, **Minimum level** (**Debug**, **Info** (default), **Warning**, **Error**), **Pause**/**Resume**, **Clear**.
- **Copy report**: the same support report as in **What's wrong?**.
- To see debug lines, also set **Core log level** to **Debug** in Settings.

## Settings

Changes apply right away. A running connection restarts when needed. Each card can be folded.

### Network

- **Proxy port (HTTP + SOCKS5)**, default 7890. Allowed 1024 to 65534. Xray profiles also use the port above it, so 65535 is out. Reconnect.
- **Skip the system proxy for** (desktop only): a list of addresses that bypass the system proxy. Default covers localhost, `127.*`, private ranges, `*.local` and `<local>`.
- **Allow connections from LAN** (default off): shares the proxy with other devices. Kova shows the address and a password; other devices sign in as `kova`. With an Xray core the LAN uses two ports above the proxy port (HTTP and SOCKS5). **Risk:** anyone on your network with the password can use your connection.
- **Switch away from a dead node** (default on): when the chosen node stops answering, moves to the fastest one that works and says so.
- **Switch servers when downloads stall** (default off) works independently of **Switch away from a dead node**. Every 40 seconds Kova downloads 32 KiB over HTTPS from `speed.cloudflare.com` through the manually selected Mihomo server, even with TUN active. The check bypasses app routing rules and never uses DIRECT. After two consecutive failures, Kova tests other servers’ latency against `speed.cloudflare.com` and aims to switch to a working server within two minutes of the stall. The downloads use up to about 3 MB per hour plus overhead. Kova checks up to 16 alternatives per attempt against Cloudflare, using additional data. If none respond and the separate dead-node check also fails twice in a row, Kova can retry using the configured **Latency test address**. Changing this option may reconnect Kova.
- **Switch to a faster server** (new in 0.3.0): default **if faster by 50 ms**; the options read **if faster by 10 ms**, **if faster by 25 ms**, **if faster by 50 ms**, **if faster by 100 ms**, **if faster by 200 ms**, **Never**. The **Fastest server** group stays on its server unless another is faster by more than this. **Never** keeps the server until it stops answering. Lower follows the fastest closely; higher avoids switching.
- **IPv6** (default on). With it off, IPv6 traffic can go around TUN; the privacy check warns about that.
- **Sniff domains** (default on): reads TLS and HTTP hostnames so domain rules also work for connections made by IP.
- **Kill switch** (beta, desktop only, default off): if the connection drops on its own, apps that use the system proxy go offline instead of around Kova, and Kova reconnects. **Disconnect** lifts it. In TUN-only mode Kova just reconnects. It does not hold programs that ignore the system proxy.
- **Keep direct connections alive after disconnecting** (desktop only, default off): when you disconnect, connections that go direct stay open until they end or the **Time limit** passes (**1 minute**, **10 minutes** (default) or **60 minutes**). Everything that goes through a server, or is blocked, closes at once, the core is left with no servers or groups, and the system proxy is released as usual. New connections go direct and don't extend the wait; with TUN on, the tunnel stays until the wait ends. Quitting Kova, the computer sleeping, changing any core setting other than the mode (TUN or LAN sharing, for one) or removing a profile ends the wait at once, and connecting stops it first. Works only with Mihomo as the core in front.
- **Anti-DPI** (beta, default off): sends the start of each connection in small pieces so simpler blocking equipment can't recognise it. Needs the Xray core. Helps when servers stop connecting; does not help against whitelists. Reconnect. Every server connection is dialled through a local Xray while it is on.

### Network rules on Windows

Requires Kova 0.7.0 or later. At the bottom of **Settings → Network**, **Network rules** shows the current physical Wi-Fi or Ethernet network as identified by its Windows network profile. The rules are stored on this device and work with TUN enabled.

- Choose **Connect**, **Disconnect**, **Rule mode**, **Global mode** or **Direct mode** for the current network. You can edit or remove saved rules. When a mode rule runs, Kova saves that routing mode and applies it to a running connection if there is one.
- After launch, the first network Kova can confirm sets its starting point. **Connect on launch** still controls startup. Saving a rule for the current network does not run it immediately. Kova waits for a switch to a different network confirmed on two consecutive checks, about 2 seconds apart. Kova checks the network again before acting and can retry if it is temporarily unable to detect it. The action runs only if Kova confirms the same network and it has a rule.
- A rule runs once per confirmed switch. A manual disconnect stays in effect on the same network. Kova skips outdated actions if you disconnect or start a new connection while it is checking. A later confirmed switch to a saved network can trigger that network’s rule.

### Routing data

Source of the GeoIP and GeoSite lists that rules use. Choose **Standard** (MetaCubeX lists, updated weekly, default), **Russia** (adds sites blocked in Russia, about 90 MB, updated every 12 hours; needed for **Only blocked sites through the proxy**) or **Custom** (two direct links, **geoip.dat address** and **geosite.dat address**, then **Download and use**; Kova checks the files can be read but cannot verify who published them). **Update now** refreshes. If a newly chosen source cannot be downloaded, it stays selected, Kova shows the error and tries again later, and the connection keeps using the data it has. When the last update failed and the data is still due, Kova tries again through the next connection, once it has been up for about 10 seconds and carries traffic, and without reconnecting. A try cut off by a dropped connection or by a change that closes connections is made again, three tries in all at most. The card says **last update failed** until an update succeeds. A change that needs a list the routing data does not have (turning on a preset, adding a GeoSite or GeoIP rule, or choosing a source without a list in use) is refused and nothing changes. If newer data from a source lacks a list in use, Kova keeps the data from before. The card shows what is installed, whether the checksum was verified and any list your presets need that is missing. Uses `github.com`.

### Cores

Shows **Mihomo**, **Xray** and **Shoes** with their installed versions. **Check for updates** (desktop) looks for newer ones; **Install** or **Update to {version}** installs it after a SHA-256 check. Shoes runs NaiveProxy servers on Linux and macOS and is installed when a profile needs it. On Android the cores come with the app.

### Updates

- **Check for updates on launch** (default on). Releases are signed; Kova installs only updates signed with its key.
- **Get beta versions** (default on only in a beta build): updates to whichever is newer, beta or stable.
- **Check now**, then **Install and restart** (Windows asks for administrator approval) or **Download update** (Android asks to confirm).

### App

- **Launch at sign-in** (desktop only, default off).
- **Start in the tray** (desktop only, default off).
- **Connect on launch** (default off).
- **Global shortcuts** (desktop only, none set by default): **Connect or disconnect** and **Show or hide the window**. Press **Record shortcut**, then the keys; Esc cancels, and the cross clears one that is set. A shortcut needs Ctrl, Alt, or the Windows or Command key with another key (F13 to F24 work alone). They work while Kova is in the background or in the tray. **Connect or disconnect** does what the Connect button does, so kept direct connections stay. A combination that another program holds is refused. On Linux with Wayland they may not work while other windows are in front.
- **Backup**: **Save...** and **Restore...**. See Backup and restore below.
- **Theme**: **Match system**, **Dark** (default), **Light**, **OLED black**, **Dim**, **Warm paper**, **High contrast**, **Night sky**, **Nord**, **Catppuccin**, **Dracula**, **Gruvbox**, **Solarized**.
- **Layout**: presets and **Edit layout** (see Dashboard).
- **Language**: **Match system** (default), English, Russian, Persian, Chinese.
- **Core log level** (default **Info**): **Debug**, **Info**, **Warning**, **Error**, **Silent**.
- **Data folder** (desktop only): **Open** shows where Kova keeps its files.
- **Quit Kova** (desktop only): disconnects and restores your system proxy.

### Servers

- **Latency test address**: default `https://www.gstatic.com/generate_204`. Must start with `http://` or `https://`. Used by latency tests and automatic groups; change it if that address is blocked. Applied like a rule change (see **Apply bar**).
- **Hide servers in**: country codes read from server names. Hidden servers are left out of the list and of the groups.
- **Hide protocols**: leave out all servers of a protocol, for example hide everything but VLESS.

### VPN (Android only)

- **Apps through the VPN**: **All apps** (default), **Only chosen** or **All but chosen**, with search, **System apps**, **Copy list** and **Paste list** (package names). Saving reconnects.
- **Server on mobile data**: a server Kova uses on mobile data and leaves on Wi-Fi. Default **Same as on Wi-Fi**. Meant for networks that only allow whitelisted sites.
- **Always-on VPN and kill switch**: opens Android's VPN settings. Turn on Always-on VPN, and **Block connections without VPN** to keep apps offline when Kova is not connected.
- **Full screen** (not on TV), **Keep running in the background** (battery exemption), **Autostart** (shown on some makers' phones) and **Quick Settings tile** (instructions).

### TUN mode (desktop only)

The switch turns TUN on. **Reconnect.**

- **Network stack**: **Mixed** (default), **System**, **gVisor**.
- **Set up routes automatically** (default on).
- **Strict route** (default on): stops DNS and traffic from leaking around the tunnel.
- **Kova service** (Windows): shows whether it is running and its version, or that it starts when TUN mode needs it. **Install** installs it (administrator approval once). **Repair or update** re-installs it when it comes from another Kova build, or when it is not running and Kova can’t start it. **Remove** uninstalls it. For installs in Program Files, upgrades and repairs copy Mihomo from the installer to the service folder if the service’s copy is missing or different. Settings offers repair in either case, even when the service is stopped. Updating Mihomo under **Cores** changes only the app’s copy. Repair may interrupt an active TUN connection.
- Linux: **Give rights** grants network rights to Kova's copy of Mihomo once (asks for your password). **Give again** after a Mihomo update.
- macOS: TUN needs Kova started with `sudo`. The system proxy works without it.

### DNS

- **Fake-IP** (default on): fastest. Turn off if an app needs real IP answers.
- **Resolvers for proxied traffic**: default `https://1.1.1.1/dns-query`, `https://dns.google/dns-query`. Comma separated; encrypted (https) resolvers keep your network from reading lookups.
- **Resolvers for direct traffic and server addresses**: default `https://common.dot.dns.yandex.net/dns-query`, `77.88.8.8`.
- **Use these settings for Clash profiles too** (default off): otherwise a Clash profile's own DNS section is kept.

### Look

Drawn over the theme. Changes show at once.

- **Import** and **Export** a `.kovatheme` file (colours, look, layouts, pictures, custom CSS; never profiles or settings). **Reset look** clears everything here and deletes the kept pictures.
- **Colours**: **Accent**, **Background**, **Cards**, **Text**. Pick or type a code like `#1e90ff`. If a text colour is unreadable on the cards, Kova uses black or white instead.
- **Font**: Onest (default), **System font**, Vazirmatn, JetBrains Mono, Pixelify Sans.
- **Density**: **Comfortable** or **Compact**.
- **Country shown as**: **Code** or **Flag**.
- **Size**, **Corners**, **Card transparency** sliders.
- **Pictures**: pick a place (**Behind every tab**, **Sidebar** (desktop), **Connect card**, or behind one tab), then **Choose picture**. PNG, JPG, WebP or animated GIF up to 10 MB; Kova keeps its own copy. **Fit** (**Fill**, **Whole picture**, **Tile**), **Position**, **Dim**, **Blur** (backgrounds only). **Save template** (desktop) saves a guide image.
- **Custom CSS** (advanced): after **Apply**, a bar asks to **Keep** it and undoes it after 15 seconds otherwise. On a computer Ctrl+Shift+K turns it off until Kova restarts.
- **Card outlines** (default on).

### Support Kova

The donation dialog and credits. Voluntary.

### What Kova connects to

Lists every outside address Kova uses. See Privacy below.

## Tray (desktop)

Left-click the tray icon to open the window. The menu has **Connect** or **Disconnect**, **Server** (the servers of the main group, up to 40), **Profile** (up to 40), **Routing mode** (**Rule**, **Global**, **Direct**), **System proxy**, **TUN mode**, **Open Kova** and **Quit Kova**. The tooltip says whether Kova is connected. Starting Kova with `--minimized` or turning on **Start in the tray** keeps the window hidden. While direct connections are kept after a disconnect, the menu also has **Disconnect now** with their number.

## The Kova service (Windows)

A small Windows service (`KovaService`) that starts Mihomo with the rights TUN needs, so Kova itself never runs as administrator. It runs only when needed: Kova starts it for a TUN connection, and it stops itself after five minutes with no connection (a core kept for direct connections counts as one) and nothing to do. Installing lets signed-in users start it, and nothing else; if Windows refuses that, the service starts with Windows instead and Kova says so. It runs only its own copy of Mihomo, stops it when the app that started it exits, and accepts only what Kova needs from it. Install, **Repair or update** and **Remove** are in Settings, TUN mode. The Windows installer registers it. Setting it up requires Kova to be in a folder ordinary users cannot change, such as Program Files (the installer refuses any other), and the service answers only the Kova that set it up. If the setup fails during an install or update, Kova is installed all the same, and you can set the service up here later. Details: [how-it-works.md](how-it-works.md#tun-mode-and-the-kova-service).

## Kill switch, Anti-DPI, smart routing

All three are beta and off by default. See Settings, Network, and Rules, Smart routing, above.

## Backup and restore

Settings, App, **Backup**. **Save...** writes one `.json` file with every profile and the settings. The file holds your subscriptions: anyone who has it can use them. An optional password (asked twice) encrypts it. **Restore...** opens a file, asks for the password if needed, shows the profiles inside and the Kova version that made it, and offers **Also restore the settings: theme, rules, DNS and the rest**. Profiles that are already present are skipped.

Kova uses backup format 4 if any subscription has a backup URL or **Switch servers when downloads stall** is on. Restoring these files requires Kova 0.8.0 or later, with or without a password. Otherwise Kova uses the oldest compatible format (1–3). Older versions reject formats they cannot read.

If local profiles in the backup add certificate authorities, Kova shows the count and asks for consent again. Choose **Restore without authorities** to leave them out or **Trust and restore** to use them.

## Languages, themes, pictures

Four languages: English, Russian, Persian (right to left) and Chinese. Twelve themes plus **Match system**. Pictures and colours are under Settings, Look. A theme file can carry all of them.

## What Kova connects to

Besides your servers:

| Address | For |
|---|---|
| `github.com` | Kova updates, cores, routing data |
| Your subscription's address | Updating a profile. Kova sends a random device ID made for this install (not a hardware ID); providers use it to count devices |
| `www.gstatic.com` (or your **Latency test address**) | Latency tests and health checks, through your servers |
| `ipwho.is`, `ipinfo.io` | The **Exit point** card |
| `ya.ru` | **What's wrong?** |
| `api.ipify.org` | **Privacy check** |
| `speed.cloudflare.com` | **Speed test**, **Check connection** and, when **Switch servers when downloads stall** is on, a 32 KiB download every 40 seconds and fallback latency tests on failure |
| `stun.cloudflare.com:3478` | **Test UDP**, through the server whose configuration you opened |
| The sites in **Site check** | Only when you run it |

No accounts, ads or telemetry.
