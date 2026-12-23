# Microsoft 365

The Mail and Calendar widgets can read a Microsoft 365 (Exchange Online)
mailbox instead of an IMAP or CalDAV server. They use Microsoft Graph and only
read: the unread count and subjects in the inbox, and the timed events in the
default calendar for the next 14 days. Nothing is sent, changed or marked as
read.

Exchange Online no longer accepts IMAP with a password and has no CalDAV, so a
sign-in through Microsoft is the only way in.

## 1. Register an app in Microsoft Entra ID

Do this once per organisation. It needs someone who may register apps in the
tenant; granting consent for the whole organisation needs an administrator.

1. In the [Entra admin center](https://entra.microsoft.com), open
   **Applications → App registrations → New registration**.
2. **Name:** `BetterTaskbar` (anything works).
   **Supported account types:** *Accounts in this organizational directory
   only*.
   **Redirect URI:** platform **Public client/native (mobile & desktop)**,
   value `http://localhost`.
3. Choose **Register**. Copy the **Application (client) ID** from the
   overview page.
4. **API permissions → Add a permission → Microsoft Graph → Delegated
   permissions:** add `Mail.Read` and `Calendars.Read`. `openid`, `profile`
   and `offline_access` are added automatically at sign-in.
5. If users may not consent to apps themselves, choose **Grant admin consent
   for <organisation>**.
6. Only if you want the **Sign in with a code** fallback: under
   **Authentication**, set **Allow public client flows** to **Yes**.

No client secret or certificate is needed: the widget is a public client and
proves itself with PKCE.

## 2. Sign in from the dashboard

1. Open **Mail** (or **Calendar**) in the dashboard.
2. Set **Source** to **Microsoft 365**.
3. Paste the **Application (client) ID**. Leave **Tenant** as
   `organizations`, or enter the tenant's domain (`contoso.no`) or ID.
4. Choose **Sign in with browser**. Your browser opens Microsoft's sign-in
   page; after you sign in it sends you back to `http://localhost:<port>`,
   where the dashboard is waiting. The tab confirms the browser step is
   complete and directs you back to the dashboard to see the result.

The sign-in and the source are saved at once. To use the same account in
another Mail or Calendar widget, set its **Source** to Microsoft 365, choose
the account and save. You do not have to sign in again.

### More than one account

1. On the **Mail** or **Calendar** page, choose **+ Add mail account** or
   **+ Add calendar** to get another widget.
2. Set its **Source** to **Microsoft 365**.
3. Choose **+ Use another account**. The application ID and tenant are filled
   in from the account you came from. Change them if the other organisation has
   its own app registration.
4. Sign in. Microsoft's page asks which account to use: pick the other one, or
   **Use another account** if it is not listed.

**Account** lists everyone who is signed in, and each widget remembers its own
choice. **Sign out** covers one account: the widgets that use it are named, and
the others carry on. An account stays in the list after you remove its last
widget, until you sign out of it.

An app registered for *this organizational directory only* accepts users from
that organisation. For an account in another one, use an app registered there,
or register yours for *any organizational directory*.

### Sign in with a code

For when the browser cannot reach the PC the dashboard runs on. The dashboard
shows a code; open `https://microsoft.com/devicelogin` on any device and enter
it. Many organisations block this method with Conditional Access, because it
is a common phishing route; then sign-in fails with `AADSTS53003`. Use the
browser sign-in instead.

## Settings

In [widgets.json](configuration.md). The first account is `m365`; more are in
`m365_accounts`, numbered `"1"` to `"15"`:

```json
"m365": {
  "client_id": "0b1e6f2a-4c3d-4e5f-8a9b-0c1d2e3f4a5b",
  "tenant": "organizations",
  "account": "you@example.com"
},
"m365_accounts": {
  "1": { "client_id": "...", "tenant": "example.org", "account": "you@example.org" }
},
"mail":     { "provider": "m365", ... },
"calendar": { "provider": "m365", "m365_account": 1, ... }
```

- `client_id`: the app registration's application id.
- `tenant`: `organizations`, or the tenant's domain or id.
- `account`: who signed in, written by the dashboard. Empty means signed out;
  the widgets then show `Sign in to Microsoft 365 in the dashboard`.
- `provider`: `"m365"` on `mail` or `calendar` uses Microsoft 365. The other
  values are `"imap"` and `"caldav"` (the defaults).
- `m365_account`: the number of the account this widget reads. Left out, it is
  the first (`m365`). A number that does not exist counts as signed out.

`refresh_secs` and `rotate_secs` work as for IMAP and CalDAV. Host, port and
password fields are ignored while the source is Microsoft 365.

## Where the sign-in is kept

The refresh token is encrypted with Windows DPAPI for your Windows user and
stored in `%APPDATA%\BetterTaskbar\m365-token.bin`, or `m365-token-<number>.bin`
for the accounts after the first. Another Windows user, or the file copied to
another PC, cannot decrypt it. Each widget process trades
it for a short-lived access token that it keeps in memory only. Tokens never
appear in `widgets.json`, in errors or in `widgets.log`.

**Sign out** in the dashboard deletes that account's file. To cut access from Microsoft's
side as well, revoke the sessions in Entra or remove the app's consent under
[My Apps](https://myapps.microsoft.com). A token belongs to one app and one
tenant, so sign out before you change the application ID or the tenant.

## How it fetches

- **Mail:** `GET /me/mailFolders/inbox?$select=unreadItemCount` for the count,
  then the 30 newest unread messages' `subject` and `from`. A message without a
  subject shows the sender.
- **Calendar:** `GET /me/calendarView` for now → +14 days, in UTC, following
  `@odata.nextLink` (only to `graph.microsoft.com`). All-day and cancelled
  events are left out, as with CalDAV. Only the default calendar is read.

See `src/m365.rs`.

## Troubleshooting

Run `bettertaskbar-widgets.exe --check=mail | more` (or `--check=calendar`).

| Message | Cause |
| --- | --- |
| `not signed in to Microsoft 365` | No sign-in yet, or it was made with another application id or tenant. |
| `sign-in expired or was revoked` | The refresh token was revoked or unused for too long (90 days by default). Sign in again. |
| `AADSTS50011` | The redirect URI `http://localhost` is missing, or under the wrong platform. It must be **Public client/native (mobile & desktop)**. |
| `AADSTS65001` / `AADSTS90094` | Consent is missing. An administrator must grant it (step 5). |
| `AADSTS700016` | No app with that id in this tenant. Check the id, or set `tenant` to your domain. |
| `AADSTS7000218` | Code sign-in without **Allow public client flows** (step 6). |
| `AADSTS53003` | Blocked by a Conditional Access policy. Try the other sign-in method, or ask IT. |
| `HTTP 403` | The app lacks `Mail.Read` or `Calendars.Read`, or consent for them. |

Signing in changes the source of the widget where sign-in started. Other
widgets keep their own source and account.
