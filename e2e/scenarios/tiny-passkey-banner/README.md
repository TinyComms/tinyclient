# tiny-passkey-banner

Proves that when a Tiny server accepts or requires built-in passkeys (`sign_in_methods` is
`"any"` or `"passkey"`), `tinyclient` reads the signed-in member's passkeys on server open and
shows a one-click **Set up passkey** migration banner when the member has none yet, hiding it once
dismissed or once a passkey exists.
