# The engine in Swift

The iOS app uses nimbra-core as a Swift package, built from `crates/nimbra-ffi` with [UniFFI](https://mozilla.github.io/uniffi-rs). This page is how to depend on it, set it up, and which calls it has. [Building for iOS](../README.md#building-for-ios) has how the package is built.

## Depending on it

The iOS app ([ios](https://github.com/nimbra-mail/ios)) depends on the Swift package by this repo's URL, in
`project.yml`; SwiftPM takes the release's XCFramework by URL and checksum, without building Rust:

```yaml
packages:
  NimbraCore:
    url: https://github.com/nimbra-mail/core
    exactVersion: <version>
```

## Setting it up

In Swift:

```swift
import NimbraCore

let engine = try Engine(
    config: EngineConfig(googleClientId: googleId, googleClientSecret: nil, microsoftClientId: microsoftId),
    dataDir: applicationSupport.path,   // the app's own folders: there is no default
    cacheDir: caches.path,
    secrets: KeychainSecretStore()      // the app's Keychain, after first unlock, this device only
)
```

Every `Engine` method blocks (network, disk or Keychain): call it from a background task, never the main actor.
The generated types are `Sendable`. Sign-in runs in `ASWebAuthenticationSession`: `beginGoogleSignIn` (or
`beginMicrosoftSignIn`) gives the authorize URL (PKCE) for the app's custom-scheme redirect, and
`finishGoogleSignIn` takes the address the session came back to. An iOS Google client has no secret, and client
ids are passed in, never built in.

## The calls

The Swift API, by area (each `Engine` method says in its doc whether it goes to the network):

| Area | Calls |
| --- | --- |
| Setup | `Engine(config:dataDir:cacheDir:secrets:)`, `flush`, `useDnsResolver` (MX and TXT lookups through the system on iOS), `coreVersion` |
| Accounts | `accounts`, `setDefaultAccount`, `moveAccount`, `accountPhoto`, `keptAccountPhoto`, `setAccountPicture`, `clearAccountPicture`, `chosenAccountPicture`, `begin`/`finishGoogleSignIn`, `begin`/`finishMicrosoftSignIn`, `cancelSignIn`, `knownServers`, `discoverServers`, `addImapAccount`, `updateImapPassword`, `removeAccount`, `isEmailAddress` |
| Mailboxes | `mailboxes`, `cachedThreads`, `refreshMailbox`, `loadMore`, `cachedAllInboxes`, `allInboxes`, `cachedEveryMailbox`, `everyMailbox`, `search` (with `peopleSearchQuery`), `labels`, `counts`, `cachedCounts` |
| Reading | `readThread`, `cachedThread`, `downloadAttachment`, `fetchRemoteImage`, `parseMailto`, `unsubscribeAction`, `brandLogo` (deprecated: `senderPicture`) |
| Sender pictures | `ownPicture`, `cachedSenderPictures`, `senderPicture`, `avatarSources`, `setAvatarSources`, `clearAvatarCache` |
| Actions | `apply` (queued when offline), `undoAction`, `moveToInbox`, `moveToLabel`, `relabel`, label CRUD, `deleteThread`, `blockSender`, `unblockSender`, `blockedSenders` |
| Snooze | `snooze`, `snoozed`, `unsnooze`, `wakeDue`, `snoozeTimes`, `parseTime`, `dayTime` |
| Writing | `startAnswer`, `messageHtml`, `splitDraftHtml`, `textToHtml`, `saveDraft`, `saveToDrafts`, `draftForThread`, `deleteDraft`, `queueSend` then `OutgoingSend.deliver`/`undo`, `unsent`, `catchUp`, `scheduleSend`, `scheduledSends`, `cancelScheduled`, `sendDue`, `sendLaterTimes`, `suggestContacts`, `learnContacts` |
| Signatures | `signatures`, `addSignature`, `updateSignature`, `deleteSignature`, `setDefaultSignature` |
| Preferences | `preferences`, `setPreferences` (the shared `Settings`), `clearKeptMail` |
| Staying current | `checkForChanges` (what to notify about), `watch` (`ChangeWatch`), `checkIntervalSeconds`, `pendingWork` (the next deadline for a timer or background task), `badgeCount`, `markReadAfterMs` |

## Sender pictures

A sender's picture comes from the first source in the user's order that has one: `business` (the BIMI logo
of a domain that passed DMARC), `gravatar` and `website` (the icon of a company's site, never a personal mail
provider's). Only `business` is on by default. Gravatar is sent a SHA-256 hash of the sender's address, which is
easy to reverse for an address someone already knows, and the reader's IP address; a site icon shows the
sender's site the reader's IP address. Say so beside their switches. Pass the row's or message's
`authenticity`: these three are asked only on `pass`, and on `fail` no source is asked. Pictures arrive as
bitmaps (`SenderPicture.kind`, an SVG already drawn into a PNG of the size asked) and are kept on the device for
every account, so ask by the size drawn in pixels.

To fill a list without waiting: show initials, call `cachedSenderPictures` for the visible rows (no network),
then `senderPicture` for the misses, a few at a time (at most 4 at once) and once per address. A `nil` from
`senderPicture` means there is none for now (asked again after a day); an error means ask again later.
`avatarSources` and `setAvatarSources` are the Settings list (a `Toggle` per source, reordered with
`.onMove`); after a change, ask again for what is shown. Clearing kept mail in Settings › Privacy also calls
`clearAvatarCache`.

Mail from one of the user's own addresses shows that account's picture: call `ownPicture(address:held:)` first
(disk, no network) and use `senderPicture` only when it is `nil`. Pass `.ownCopy` only for the account's own
copies of what the user wrote: a message whose `ownCopy` is true (in a thread, the user's own replies), and rows
listed in Sent, Drafts, the outbox or send later. Everything else, the Inbox included and mail to self that is not the sent copy, is
`.received(authenticity:)` with the row's or message's `authenticity`: the picture shows only on `pass`, as
for any sender, so a forged "From: me" never wears the user's picture.

## Account pictures

An account's picture is, in turn: the one the user chose (`setAccountPicture(accountId:bytes:)`, "Choose a
picture…"), the provider's photo (Gmail's profile, Microsoft Graph's `/me/photo`), or the Gravatar of the
account's address while the `gravatar` source is on. `keptAccountPhoto` gives it from the device at once;
`accountPhoto` (network) asks the provider again, and Gravatar when the provider has none and the source is on.
A chosen picture is kept in the account's encrypted store and never sent anywhere: scale it down first (at most
1 MB, a PNG, JPEG, GIF or WebP of 32 to 2048 pixels a side; anything else is `invalid`). `chosenAccountPicture`
says whether there is one to offer "Remove picture" (`clearAccountPicture`). Clearing kept mail keeps it;
removing the account deletes it. An Outlook account signed in before this version answers `notAllowed` until
it signs in again: the sign-in now also asks for Microsoft Graph's `User.Read`, for the photo alone.

## Searching for a person

`peopleSearchQuery(address:)` (memory only) gives the search for mail exchanged with someone, `with:` and the
address: from them, to them or copied to them. Pass it to `search` on any account, alone or with other words
(`with:ana@example.com invoice`); Gmail and IMAP servers (Microsoft's included) each run it as their own
search. It is `nil` for anything but one plain address, and `search` refuses a `with:` that does not hold one.
