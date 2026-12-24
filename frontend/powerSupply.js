// Output switch and voltage of an instrument. The server's state is the only truth: a control
// changes when the server reports the change, whoever made it. docs/timeline-ui-spec.md, "Supply view".

/** A second press this soon is a double click, not a decision. */
const SUPPLY_CONFIRM_AFTER_MS = 400;
const SUPPLY_PRESETS = [1800, 2500, 3000, 3300, 5000];

export const supplyVolts = mv => `${(mv / 1000).toFixed(2)} V`;

/** What the typed text means: { mv } or { error }. */
export function supplyParse(text, limits) {
    const volts = Number(String(text).trim().replace(',', '.'));
    const range = `${supplyVolts(limits.min)} to ${supplyVolts(limits.max)}`;
    if (!String(text).trim() || !Number.isFinite(volts)) return { error: `Enter a voltage from ${range}` };
    const mv = Math.round(volts * 1000);
    if (mv < limits.min || mv > limits.max) return { error: `Allowed: ${range}` };
    return { mv };
}

function supplySend(source, control, value) {
    return new Promise((resolve, reject) => {
        const url = new URL('/api/v1/control', location.href);
        url.protocol = location.protocol === 'https:' ? 'wss:' : 'ws:';
        const socket = new WebSocket(url);
        const finish = (settle, result) => { clearTimeout(timer); settle(result); socket.close(); };
        const timer = setTimeout(() => finish(reject, new Error('No answer. The state shown is what the server reports.')), 5000);
        socket.onopen = () => socket.send(JSON.stringify({ id: 'supply', type: 'instrument.set', source_id: source, control, value, origin: 'browser' }));
        socket.onmessage = event => {
            const reply = JSON.parse(event.data);
            if (reply.id !== 'supply') return;
            if (reply.ok) finish(resolve, reply);
            else finish(reject, new Error(reply.error?.message || reply.error || 'Refused'));
        };
        socket.onerror = socket.onclose = () => finish(reject, new Error('The server cannot be reached.'));
    });
}

export function powerCreateSupply(root, source) {
    let limits = null;      // allowed voltage, or null without control over it
    let active = null;      // the state the server reported last
    let typed = false;      // the field holds something that is not applied
    let armedAt = 0;        // when "Confirm" appeared, 0 without it
    let waiting = false;
    let failure = '';
    let built = '';
    const part = name => root.querySelector(`[data-part="${name}"]`);

    function configure(info) {
        const policy = info.policy || {};
        const controls = (info.controls || []).map(control => control.id);
        const output = policy.output === 'allow' && controls.includes('output');
        limits = controls.includes('voltage') && policy.voltage_mv ? policy.voltage_mv : null;
        const wanted = JSON.stringify([output, limits]);
        if (wanted === built) return;
        built = wanted;
        root.hidden = !output && !limits;
        root.replaceChildren();
        if (root.hidden) return;
        if (output) {
            root.insertAdjacentHTML('beforeend', '<button type="button" class="power-output" role="switch" aria-checked="false" data-part="output"></button>');
            part('output').onclick = () => send('output', !active.output);
        }
        if (limits) {
            root.insertAdjacentHTML('beforeend', `
                <label>Voltage <input type="number" inputmode="decimal" step="0.1" data-part="voltage"> V</label>
                <span class="power-presets"></span>
                <button type="button" data-part="apply"></button>
                <button type="button" data-part="cancel">Cancel</button>`);
            const field = part('voltage');
            field.min = limits.min / 1000;
            field.max = limits.max / 1000;
            field.oninput = () => { typed = true; armedAt = 0; failure = ''; show(); };
            field.onkeydown = event => {
                if (event.key === 'Enter' && !event.repeat) apply();
                if (event.key === 'Escape') cancel();
                event.stopPropagation();
            };
            part('apply').onclick = apply;
            part('cancel').onclick = cancel;
            for (const mv of SUPPLY_PRESETS.filter(value => value >= limits.min && value <= limits.max)) {
                const preset = document.createElement('button');
                preset.type = 'button';
                preset.textContent = (mv / 1000).toFixed(1);
                preset.title = `Fill in ${supplyVolts(mv)}; nothing is sent before Apply`;
                preset.onclick = () => { field.value = mv / 1000; field.oninput(); };
                root.querySelector('.power-presets').append(preset);
            }
        }
        root.insertAdjacentHTML('beforeend', '<span class="power-note" data-part="message" role="status"></span>');
        show();
    }

    function cancel() {
        typed = false;
        armedAt = 0;
        failure = '';
        show();
    }

    function apply() {
        const { mv } = supplyParse(part('voltage').value, limits);
        if (mv === undefined || waiting || !active?.connected || mv === active.voltage_mv) return;
        if (active.output && !armedAt) {
            armedAt = performance.now();
            show();
            return;
        }
        if (active.output && performance.now() - armedAt < SUPPLY_CONFIRM_AFTER_MS) return;
        send('voltage', mv);
    }

    async function send(control, value) {
        if (waiting) return;
        waiting = true;
        armedAt = 0;
        failure = '';
        show();
        try {
            await supplySend(source, control, value);
            if (control === 'voltage') typed = false;
        } catch (error) {
            failure = error.message;
        } finally {
            waiting = false;
            show();
        }
    }

    function update(state) {
        const before = active;
        active = state;
        if (before && ['connected', 'output', 'voltage_mv', 'requested_by', 'confirmed'].every(key => before[key] === state[key])) return;
        // The question was about another state.
        if (before) armedAt = 0;
        show();
    }

    function show() {
        if (!active || root.hidden || !built) return;
        const blocked = waiting || !active.connected;
        const output = part('output');
        if (output) {
            output.setAttribute('aria-checked', String(active.output));
            output.textContent = active.output ? 'Output on' : 'Output off';
            output.disabled = blocked;
        }
        const unit = supplyVolts(active.voltage_mv);
        let note = active.requested_by === 'config' ? '' : `Set by ${active.requested_by}${active.confirmed ? '' : ', sent but not confirmed by the device'}`;
        if (limits) {
            const field = part('voltage');
            if (!typed) field.value = active.voltage_mv / 1000;
            const wanted = supplyParse(field.value, limits);
            const change = wanted.mv !== undefined && wanted.mv !== active.voltage_mv;
            field.disabled = !active.connected;
            part('apply').disabled = blocked || !change;
            part('apply').textContent = `${armedAt ? 'Confirm' : 'Apply'}${change ? ` ${supplyVolts(wanted.mv)}` : ''}`;
            part('apply').classList.toggle('active', !!armedAt);
            part('cancel').hidden = !typed;
            if (wanted.error) note = wanted.error;
            else if (armedAt) note = `Change from ${unit} to ${supplyVolts(wanted.mv)} while the output is on?`;
            else if (change && active.output) note = `Now ${unit}. The board may restart.`;
        }
        if (waiting) note = 'Waiting for the device…';
        if (!active.connected) note = 'Not connected';
        part('message').textContent = failure || note;
        part('message').classList.toggle('failed', !!failure);
    }

    return { configure, update };
}
