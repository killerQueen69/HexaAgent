import GObject from 'gi://GObject';
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Soup from 'gi://Soup';
import St from 'gi://St';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as PopupMenu from 'resource:///org/gnome/shell/ui/popupMenu.js';
import * as QuickSettings from 'resource:///org/gnome/shell/ui/quickSettings.js';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

function readBridgeInfo() {
    const home = GLib.get_home_dir();
    const xdg = GLib.getenv('XDG_CONFIG_HOME');
    const paths = [];
    if (xdg)
        paths.push(`${xdg}/HexaAgent/widgets/bridge.json`);
    paths.push(`${home}/.config/HexaAgent/widgets/bridge.json`);
    paths.push(`${home}/.var/app/homes.hexatech.HexaAgent/config/HexaAgent/widgets/bridge.json`);

    for (const path of paths) {
        try {
            const file = Gio.File.new_for_path(path);
            if (!file.query_exists(null))
                continue;
            const [ok, bytes] = file.load_contents(null);
            if (!ok)
                continue;
            const text = new TextDecoder('utf-8').decode(bytes);
            const info = JSON.parse(text);
            if (info && info.port && info.token)
                return info;
        } catch (_e) {
            // Try next candidate path.
        }
    }
    return null;
}

const HexaQuickToggle = GObject.registerClass(
class HexaQuickToggle extends QuickSettings.QuickMenuToggle {
    _init() {
        super._init({
            title: 'HexaAgent',
            subtitle: 'Home Assistant',
            iconName: 'preferences-system-symbolic',
            toggleMode: false,
        });

        this.menu.setHeader('preferences-system-symbolic', 'HexaAgent', 'Home Assistant Widgets');

        this._searchQuery = '';
        this._lastSnap = null;
        const searchRow = new PopupMenu.PopupBaseMenuItem({reactive: false, can_focus: false});
        this._searchEntry = new St.Entry({
            hint_text: 'Search entities…',
            can_focus: true,
            x_expand: true,
        });
        this._searchEntry.clutter_text.connect('text-changed', () => {
            this._searchQuery = this._searchEntry.get_text().trim().toLowerCase();
            if (this._lastSnap)
                this._renderSnapshot(this._lastSnap);
        });
        searchRow.add_child(this._searchEntry);
        this.menu.addMenuItem(searchRow);

        this._scrollSection = new PopupMenu.PopupMenuSection();
        this._scrollView = new St.ScrollView({
            style: 'max-height: 280px;',
            hscrollbar_policy: St.PolicyType.NEVER,
            vscrollbar_policy: St.PolicyType.AUTOMATIC,
            overlay_scrollbars: true,
        });
        this._section = new PopupMenu.PopupMenuSection();
        this._scrollView.set_child(this._section.actor);
        this._scrollSection.actor.add_child(this._scrollView);
        this.menu.addMenuItem(this._scrollSection);
        this.menu.addMenuItem(new PopupMenu.PopupSeparatorMenuItem());

        const refreshItem = new PopupMenu.PopupMenuItem('Refresh');
        refreshItem.connect('activate', () => this._refreshAll());
        this.menu.addMenuItem(refreshItem);

        this._session = new Soup.Session({timeout: 30});
        this._destroyed = false;
        this._version = 0;
        this._pollTimer = 0;

        this.connect('clicked', () => this.menu.open());
        this._pollLoop();
    }

    _request(method, path, bodyObj, callback) {
        const info = readBridgeInfo();
        if (!info) {
            callback(null, 'HexaAgent not running');
            return;
        }
        const msg = Soup.Message.new(method, `http://127.0.0.1:${info.port}${path}`);
        msg.request_headers.append('Authorization', `Bearer ${info.token}`);
        if (bodyObj !== null) {
            const encoded = new TextEncoder().encode(JSON.stringify(bodyObj));
            msg.set_request_body_from_bytes('application/json', GLib.Bytes.new(encoded));
        }
        this._session.send_and_read_async(msg, GLib.PRIORITY_DEFAULT, null, (_sess, res) => {
            if (this._destroyed)
                return;
            try {
                const bytes = this._session.send_and_read_finish(res);
                if (msg.status_code !== 200) {
                    callback(null, `HTTP ${msg.status_code}`);
                    return;
                }
                const text = new TextDecoder('utf-8').decode(bytes.get_data());
                callback(JSON.parse(text), null);
            } catch (e) {
                callback(null, e.message);
            }
        });
    }

    _pollLoop() {
        if (this._destroyed)
            return;
        const path = '/v1/entities';
        this._request('GET', path, null, (snap, err) => {
            if (this._destroyed)
                return;
            if (snap) {
                this._version = snap.version || this._version;
                this._renderSnapshot(snap);
                this._schedulePoll(4000);
            } else {
                this._version = 0;
                this._renderOffline(err || 'HexaAgent offline');
                this._schedulePoll(5000);
            }
        });
    }

    _schedulePoll(delayMs) {
        if (this._pollTimer) {
            GLib.Source.remove(this._pollTimer);
            this._pollTimer = 0;
        }
        this._pollTimer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, delayMs, () => {
            this._pollTimer = 0;
            this._pollLoop();
            return GLib.SOURCE_REMOVE;
        });
    }

    _execute(id, action) {
        this._request('POST', '/v1/execute', {entity_id: id, action}, () => {
            this._version = 0;
            this._schedulePoll(100);
        });
    }

    _refreshAll() {
        this._request('POST', '/v1/refresh', {}, snap => {
            if (snap) {
                this._version = snap.version || this._version;
                this._renderSnapshot(snap);
            }
        });
    }

    _renderOffline(message) {
        this.subtitle = 'Offline';
        this._section.removeAll();
        const item = new PopupMenu.PopupMenuItem(message, {reactive: false});
        this._section.addMenuItem(item);
    }

    _renderSnapshot(snap) {
        this._lastSnap = snap;
        const allItems = snap.items || [];
        const firstSensor = allItems.find(i => i.kind === 'sensor');
        this.subtitle = firstSensor
            ? `${firstSensor.label}: ${firstSensor.display_value}`
            : (snap.ha_status === 'connected' ? `${allItems.length} entities` : snap.ha_status);

        const q = this._searchQuery;
        const items = q
            ? allItems.filter(w =>
                (w.label || '').toLowerCase().includes(q)
                || (w.entity_id || '').toLowerCase().includes(q))
            : allItems;

        this._section.removeAll();
        if (items.length === 0) {
            this._section.addMenuItem(
                new PopupMenu.PopupMenuItem(
                    allItems.length > 0 ? 'No matching entities' : 'Enable Native widgets in HexaAgent → Settings',
                    {reactive: false}
                )
            );
            return;
        }

        for (const w of items) {
            if (w.kind === 'switch') {
                const row = new PopupMenu.PopupSwitchMenuItem(w.label, w.is_on === true);
                row.connect('toggled', (_item, state) => {
                    this._execute(w.id, state ? 'on' : 'off');
                });
                this._section.addMenuItem(row);
            } else if (w.kind === 'button') {
                const row = new PopupMenu.PopupMenuItem(w.label);
                row.connect('activate', () => this._execute(w.id, 'trigger'));
                this._section.addMenuItem(row);
            } else {
                const row = new PopupMenu.PopupBaseMenuItem({reactive: true});
                row.add_child(new St.Label({text: w.label, x_expand: true}));
                row.add_child(new St.Label({
                    text: w.display_value,
                    style_class: 'popup-inactive-menu-item',
                }));
                row.connect('activate', () => this._execute(w.id, 'refresh'));
                this._section.addMenuItem(row);
            }
        }
    }

    destroy() {
        this._destroyed = true;
        if (this._pollTimer) {
            GLib.Source.remove(this._pollTimer);
            this._pollTimer = 0;
        }
        this._session.abort();
        super.destroy();
    }
});

const HexaIndicator = GObject.registerClass(
class HexaIndicator extends QuickSettings.SystemIndicator {
    _init() {
        super._init();
        this._toggle = new HexaQuickToggle();
        this.quickSettingsItems.push(this._toggle);
    }

    destroy() {
        this.quickSettingsItems.forEach(item => item.destroy());
        super.destroy();
    }
});

export default class HexaAgentWidgetsExtension extends Extension {
    enable() {
        this._indicator = new HexaIndicator();
        Main.panel.statusArea.quickSettings.addExternalIndicator(this._indicator);
    }

    disable() {
        this._indicator?.destroy();
        this._indicator = null;
    }
}
