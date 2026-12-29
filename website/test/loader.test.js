import assert from 'node:assert/strict';
import test from 'node:test';
import { bootRune, selectGpuVariant } from '../public/loader.js';

function browser(search = '') {
    const data = new Map();
    const eventTarget = new EventTarget();
    const options = {
        search, eventTarget, global: {},
        navigator: { gpu: { requestAdapter: async () => ({}) } },
        storage: {
            getItem: key => data.get(key),
            setItem: (key, value) => data.set(key, value),
            removeItem: key => data.delete(key),
        },
        location: { reload: () => options.reloads++ },
        reloads: 0,
        importModule: async () => ({ default() {} }),
    };
    options.fail = stage => eventTarget.dispatchEvent(
        new CustomEvent('runegpufallback', { cancelable: true, detail: { stage } }),
    );
    return options;
}

for (const stage of ['init', 'device_lost']) {
    test(`automatic WebGPU recovers once after ${stage}`, async () => {
        const page = browser();
        assert.equal((await bootRune(page)).variant, 'webgpu');
        if (stage === 'device_lost') page.global.__runeWebGpuReady();
        assert.equal(page.fail(stage), false);
        page.fail(stage);
        assert.equal(page.reloads, 1);
        assert.equal((await selectGpuVariant(page)).variant, 'webgl');
        assert.equal((await selectGpuVariant(page)).variant, 'webgpu');
    });
}

test('explicit renderers and unavailable storage never cause a reload', async () => {
    for (const search of ['?renderer=webgpu', '?renderer=webgl', '']) {
        const page = browser(search);
        if (!search) page.storage = null;
        await bootRune(page);
        assert.equal(page.fail('device_lost'), true);
        assert.equal(page.reloads, 0);
    }
});
