import assert from 'node:assert/strict';
import test from 'node:test';
import { FAILURE_MESSAGE, RETRY_LABEL, revealFailure } from '../public/recovery.js';

function element(initial = {}) {
    return { hidden: false, textContent: '', onclick: null, ...initial };
}

test('a failure after the preview became ready restores the poster and a visible Retry', () => {
    // Post-ready state: ready hid the poster, progress and pill.
    const ui = {
        poster: element({ hidden: true }),
        progress: element({ hidden: true }),
        pill: element({ hidden: true }),
        pillText: element({ textContent: 'Starting' }),
        pillBtn: element({ hidden: true }),
    };
    let retries = 0;
    revealFailure(ui, () => { retries += 1; });
    assert.equal(ui.poster.hidden, false);
    assert.equal(ui.progress.hidden, true);
    assert.equal(ui.pill.hidden, false);
    assert.equal(ui.pillText.textContent, FAILURE_MESSAGE);
    assert.equal(ui.pillBtn.hidden, false);
    assert.equal(ui.pillBtn.textContent, RETRY_LABEL);
    ui.pillBtn.onclick();
    assert.equal(retries, 1);
    assert.equal(ui.pillBtn.hidden, true);
});

test('a failure while loading keeps the poster and shows Retry', () => {
    const ui = {
        poster: element({ hidden: false }),
        progress: element({ hidden: false }),
        pill: element({ hidden: true }),
        pillText: element({ textContent: 'Loading' }),
        pillBtn: element({ hidden: true }),
    };
    let retries = 0;
    revealFailure(ui, () => { retries += 1; });
    assert.equal(ui.poster.hidden, false);
    assert.equal(ui.progress.hidden, true);
    assert.equal(ui.pill.hidden, false);
    assert.equal(ui.pillBtn.hidden, false);
    assert.equal(ui.pillBtn.textContent, RETRY_LABEL);
    ui.pillBtn.onclick();
    assert.equal(retries, 1);
});
