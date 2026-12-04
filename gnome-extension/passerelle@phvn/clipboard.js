// Which clipboard content to hand to the agent. Kept free of GNOME Shell
// imports so that it runs under plain gjs in the tests.

// Same order as St.Clipboard.get_text().
const TEXT_MIMETYPES = ['text/plain;charset=utf-8', 'UTF8_STRING', 'text/plain', 'STRING'];
const PNG_MIMETYPE = 'image/png';
// Set to "secret" by KeePassXC and Bitwarden.
const SECRET_HINT = 'x-kde-passwordManagerHint';

/**
 * Picks the content to read, text before image, and withholds it when a
 * password manager marked it secret.
 *
 * @param {string[]} mimetypes types offered by the clipboard owner
 * @param {(mimetype: string) => Promise<?Uint8Array>} fetch reads one type,
 *   null when the transfer fails
 * @returns {Promise<{kind: string, data: ?Uint8Array, secret: boolean}>}
 *   kind is "text", "png" or "none"; data is null when secret or "none"
 */
export async function readClipboard(mimetypes, fetch) {
    const mimetype = TEXT_MIMETYPES.find(t => mimetypes.includes(t)) ??
        (mimetypes.includes(PNG_MIMETYPE) ? PNG_MIMETYPE : null);
    const kind = mimetype === null ? 'none' : mimetype === PNG_MIMETYPE ? 'png' : 'text';

    if (mimetypes.includes(SECRET_HINT)) {
        const hint = await fetch(SECRET_HINT);
        // A hint that cannot be read is taken as secret.
        if (hint === null || new TextDecoder().decode(hint).trim() === 'secret')
            return {kind, data: null, secret: true};
    }

    const data = mimetype === null ? null : await fetch(mimetype);
    return data === null
        ? {kind: 'none', data: null, secret: false}
        : {kind, data, secret: false};
}
