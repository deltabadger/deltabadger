# Account settings

Account settings hold what is yours alone: name, email, password, language, time zone and display currency. Open the **Settings** menu at the bottom of the sidebar and choose **Account**; what you change there applies to your own login only. The number at the top of the page is the Deltabadger version you are running.

On the desktop app this page has no email, password or two-factor rows, and there is no **Logout**: the app has one account and always opens signed in. It adds **Sign in a browser**, which shows a one-time code to sign a browser or an AI assistant in; see [Desktop app](04-desktop-app.md#the-first-start).

## Name, email and password

- **Name** — type a **New name** and press **Update**.
- **Email** — enter the **New email** and your **Current password**, then **Update**. A confirmation link goes to the new address, and the page shows "Currently, waiting confirmation for: …" until you click it. The old address stays in use until then. This needs a working email provider (see [Email notifications](28-email-notifications.md)).
- **Password** — enter your **Current password**, the **New password** and **Confirm new password**, then **Update**. The checklist under the fields shows what is required: at least 8 characters, an uppercase and a lowercase letter, a digit and a symbol. You stay signed in.

## Forgot your password

With email set up (see [Email notifications](28-email-notifications.md)), **Forgot your password?** on the login page mails you a reset link.

Without email, no link can be sent, and the page says so. Whoever runs the install can then set a new password from its command line:

```bash
# Docker: in the running container
docker exec -it -u deltabadger <container> deltabadger reset-password you@example.com

# Docker Compose
docker compose exec -u deltabadger deltabadger deltabadger reset-password you@example.com

# Umbrel: in the umbrelOS terminal (Settings → Advanced settings → Terminal) or over SSH
sudo docker exec -it -u deltabadger deltabadger_web_1 deltabadger reset-password you@example.com
```

It asks for the new password twice and shows nothing as you type. Two more ways:

- `--generate` makes a strong password and prints it once. It only does this on a terminal, so the password never ends up in a log.
- `--stdin` reads the password from a pipe, for scripts: `printf '%s\n' "$NEW_PASSWORD" | docker exec -i -u deltabadger <container> deltabadger reset-password you@example.com --stdin`.

The new password follows the same rules as the form above. The command also:

- signs that account out everywhere;
- lifts a lock from too many wrong passwords;
- confirms an account that never got its confirmation email;
- ends any reset link mailed earlier.

Two-factor stays on: sign-in still asks for the code. API tokens and connected MCP clients keep working.

It works while Deltabadger runs, and needs no restart. Nothing on the web can trigger it: it takes someone who can already run commands where Deltabadger is installed. The desktop app doesn't need it, as it has no password.

## Language, Timezone & Currency

Three pickers, each saved as soon as you change it.

- Language — English, Deutsch, Nederlands, Français, Español, Português, Italiano, Polski, Русский, Čeština, Slovenčina, Dansk, Svenska, Ελληνικά, Български. A language picked on the login page before signing in is used for that session; the one saved here is used whenever the URL does not name one.
- Timezone — used for every time Deltabadger shows you: bot logs and orders, chart labels, the Starting time picker and Tracker transaction dates. The line under the pickers shows the current time in the selected zone so you can check it.
- Currency — USD, EUR, GBP, CHF or PLN. Profits and portfolio totals are shown in this currency; bots keep trading in their own quote asset. The rate comes from your market data provider (see [Market data](26-market-data.md)); while it cannot be fetched, figures fall back to USD rather than showing the wrong symbol.

## Second Factor Authentication

The **Enable 2FA** / **Disable 2FA** button lives on this page. See [Two-factor authentication](25-two-factor-authentication.md).

## Wash sale protection

Some tax systems disallow a loss if you buy the same asset back too soon. Switch this on, pick the jurisdiction whose window applies to you, and every bot on the account leaves an asset out of every buy for that long after a sale that realised a loss — the money carries to the next asset instead. Selling is never blocked.

It is set here rather than per bot because what counts as a loss is a fact about the taxpayer: two bots holding the same asset would otherwise undo each other's harvest. The box lists every asset inside a window right now, across all bots, with the days remaining.

Deltabadger asks you to choose the first time you arm anything that can sell, and "don't apply this rule" is one of the answers. Until you answer one way or the other it keeps asking, because a switch left off cannot say whether you decided against it or never saw it.

Sales you make on the exchange yourself count too, from the next account sync. See [Direct indexing](13-direct-indexing.md) for the limits.

## Hide balances

A switch in the **Settings** menu, not on the Account page, that removes money figures from the Bots and Tracker pages. It is per user. A running bot's amount fields are hidden too; a stopped bot's stay visible, so you can still edit them.

## Admin widgets

The admin's Account page carries two more widgets: **Multiple Accounts** (see [Multiple users](27-multiple-users.md)) and **Email Notifications** (see [Email notifications](28-email-notifications.md)). Other users do not see them.

## Logout

**Logout** is the last item in the **Settings** menu. It ends the session and invalidates every **Remember me** cookie for your account, so a browser that was remembered elsewhere has to sign in again.
