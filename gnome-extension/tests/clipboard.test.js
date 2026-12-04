// Run with: gjs -m gnome-extension/tests/clipboard.test.js
import System from 'system';

import {readClipboard, readStableClipboard} from '../passerelle@phvn/clipboard.js';

// A clipboard offering `offers` (mimetype -> string, raw bytes, or null for a
// transfer that fails), which records the types read.
function fakeClipboard(offers) {
    const fetched = [];
    const fetch = mimetype => {
        fetched.push(mimetype);
        const value = offers[mimetype];
        if (value === null || value instanceof Uint8Array)
            return Promise.resolve(value);
        return Promise.resolve(new TextEncoder().encode(value));
    };
    return {mimetypes: Object.keys(offers), fetch, fetched};
}

async function read(offers) {
    const clipboard = fakeClipboard(offers);
    const {kind, data, secret} = await readClipboard(clipboard.mimetypes, clipboard.fetch);
    const text = data === null ? null : new TextDecoder().decode(data);
    return {kind, text, secret, fetched: clipboard.fetched};
}

const cases = {
    'text wins over an image': [
        {'image/png': 'PNG', 'text/plain;charset=utf-8': 'hello'},
        {kind: 'text', text: 'hello', secret: false, fetched: ['text/plain;charset=utf-8']}],
    'XWayland text': [
        {'TARGETS': '', 'UTF8_STRING': 'hello', 'STRING': 'latin'},
        {kind: 'text', text: 'hello', secret: false, fetched: ['UTF8_STRING']}],
    'image alone': [
        {'image/png': 'PNG'},
        {kind: 'png', text: 'PNG', secret: false, fetched: ['image/png']}],
    'neither text nor PNG': [
        {'text/html': '<b>x</b>', 'image/jpeg': 'JPG'},
        {kind: 'none', text: null, secret: false, fetched: []}],
    'failed transfer': [
        {'text/plain': null},
        {kind: 'none', text: null, secret: false, fetched: ['text/plain']}],
    'secret text is never read': [
        {'text/plain;charset=utf-8': 'hunter2', 'x-kde-passwordManagerHint': 'secret'},
        {kind: 'text', text: null, secret: true, fetched: ['x-kde-passwordManagerHint']}],
    'secret without text or image': [
        {'x-kde-passwordManagerHint': 'secret'},
        {kind: 'none', text: null, secret: true, fetched: ['x-kde-passwordManagerHint']}],
    'unreadable hint counts as secret': [
        {'UTF8_STRING': 'hunter2', 'x-kde-passwordManagerHint': null},
        {kind: 'text', text: null, secret: true, fetched: ['x-kde-passwordManagerHint']}],
    'other hint value is not secret': [
        {'UTF8_STRING': 'hello', 'x-kde-passwordManagerHint': 'accept'},
        {kind: 'text', text: 'hello', secret: false, fetched: ['x-kde-passwordManagerHint', 'UTF8_STRING']}],
    'Latin-1 STRING is handed over as UTF-8': [
        {'STRING': new Uint8Array([0x63, 0x61, 0x66, 0xe9])},
        {kind: 'text', text: 'café', secret: false, fetched: ['STRING']}],
};

// A clipboard that switches from `first` to `second` offers right after its
// types are first listed, as when a copy lands while the content is read.
async function readSwitching(first, second) {
    let generation = 0;
    const current = () => (generation === 0 ? first : second);
    const mimetypes = () => {
        const types = Object.keys(current());
        generation = 1;
        return types;
    };
    const fetch = mimetype => {
        const value = current()[mimetype];
        return Promise.resolve(value === undefined ? null : new TextEncoder().encode(value));
    };
    const {kind, data, secret} = await readStableClipboard(mimetypes, fetch, () => generation);
    return {kind, text: data === null ? null : new TextDecoder().decode(data), secret};
}

const switchingCases = {
    'a secret copied during the read is caught': [
        {'UTF8_STRING': 'hello'},
        {'UTF8_STRING': 'hunter2', 'x-kde-passwordManagerHint': 'secret'},
        {kind: 'text', text: null, secret: true}],
    'a plain copy during the read is read again': [
        {'UTF8_STRING': 'old'},
        {'UTF8_STRING': 'new'},
        {kind: 'text', text: 'new', secret: false}],
};

let failures = 0;
for (const [name, [offers, expected]] of Object.entries(cases)) {
    const actual = JSON.stringify(await read(offers));
    const ok = actual === JSON.stringify(expected);
    print(`${ok ? 'ok' : 'FAIL'} - ${name}${ok ? '' : `\n  expected ${JSON.stringify(expected)}\n  actual   ${actual}`}`);
    failures += ok ? 0 : 1;
}
for (const [name, [first, second, expected]] of Object.entries(switchingCases)) {
    const actual = JSON.stringify(await readSwitching(first, second));
    const ok = actual === JSON.stringify(expected);
    print(`${ok ? 'ok' : 'FAIL'} - ${name}${ok ? '' : `\n  expected ${JSON.stringify(expected)}\n  actual   ${actual}`}`);
    failures += ok ? 0 : 1;
}
System.exit(failures ? 1 : 0);
