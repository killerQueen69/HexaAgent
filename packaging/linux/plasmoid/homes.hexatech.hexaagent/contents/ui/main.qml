import QtQuick
import QtQuick.Layouts
import QtQuick.Controls as QQC2
import org.kde.plasma.plasmoid
import org.kde.plasma.components as PlasmaComponents
import org.kde.plasma.extras as PlasmaExtras
import org.kde.kirigami as Kirigami
import org.kde.plasma.plasma5support as Plasma5Support

PlasmoidItem {
    id: root

    property var widgetItems: []
    property string searchQuery: ""
    property var filteredItems: {
        var q = searchQuery.trim().toLowerCase()
        if (q.length === 0) return widgetItems
        return widgetItems.filter(function(item) {
            return (item.label || "").toLowerCase().indexOf(q) !== -1
                || (item.entity_id || "").toLowerCase().indexOf(q) !== -1
        })
    }
    property string haStatus: "offline"
    property bool loading: true
    property string errorText: ""

    switchWidth: Kirigami.Units.gridUnit * 14
    switchHeight: Kirigami.Units.gridUnit * 10

    Plasma5Support.DataSource {
        id: execSource
        engine: "executable"
        connectedSources: []

        onNewData: function(sourceName, data) {
            var stdout = (data["stdout"] || "").trim()
            var exitCode = data["exit code"]
            execSource.disconnectSource(sourceName)

            if (sourceName.indexOf("widget list") !== -1) {
                root.loading = false
                if (exitCode === 0 && stdout.length > 0) {
                    try {
                        var parsed = JSON.parse(stdout)
                        root.widgetItems = parsed.items || []
                        root.haStatus = parsed.ha_status || "offline"
                        root.errorText = ""
                    } catch (e) {
                        root.errorText = "Invalid widget snapshot"
                    }
                } else {
                    root.errorText = (data["stderr"] || "HexaAgent is not running").trim()
                }
            } else {
                refreshTimer.restart()
                fetchState()
            }
        }
    }

    function fetchState() {
        execSource.connectSource("hexa-agent widget list --all --json")
    }

    function runAction(kind, id) {
        var cmd = kind === "switch" ? "toggle" : (kind === "button" ? "trigger" : "refresh")
        if (cmd === "refresh") {
            execSource.connectSource("hexa-agent widget refresh")
        } else {
            execSource.connectSource("hexa-agent widget " + cmd + " '" + id.replace(/'/g, "") + "'")
        }
    }

    Timer {
        id: refreshTimer
        interval: 4000
        running: true
        repeat: true
        triggeredOnStart: true
        onTriggered: root.fetchState()
    }

    compactRepresentation: MouseArea {
        id: compactRoot
        onClicked: root.expanded = !root.expanded
        Layout.minimumWidth: compactRow.implicitWidth + Kirigami.Units.smallSpacing * 2

        RowLayout {
            id: compactRow
            anchors.centerIn: parent
            spacing: Kirigami.Units.smallSpacing

            Kirigami.Icon {
                source: "hexa-agent"
                Layout.preferredWidth: Kirigami.Units.iconSizes.smallMedium
                Layout.preferredHeight: Kirigami.Units.iconSizes.smallMedium
            }

            PlasmaComponents.Label {
                visible: root.widgetItems.length > 0 && root.widgetItems[0].kind === "sensor"
                text: root.widgetItems.length > 0 ? root.widgetItems[0].display_value : ""
                font.bold: true
            }
        }
    }

    fullRepresentation: ColumnLayout {
        Layout.minimumWidth: Kirigami.Units.gridUnit * 18
        Layout.preferredWidth: Kirigami.Units.gridUnit * 18
        Layout.minimumHeight: Kirigami.Units.gridUnit * 16
        Layout.preferredHeight: Kirigami.Units.gridUnit * 16
        Layout.maximumHeight: Kirigami.Units.gridUnit * 16
        spacing: Kirigami.Units.smallSpacing

        PlasmaExtras.PlasmoidHeading {
            RowLayout {
                anchors.fill: parent
                PlasmaExtras.Heading {
                    level: 3
                    text: "HexaAgent"
                    Layout.fillWidth: true
                }
                PlasmaComponents.Label {
                    text: root.haStatus === "connected" ? "Connected" : root.haStatus
                    opacity: 0.7
                    font.pointSize: Kirigami.Theme.smallFont.pointSize
                }
                PlasmaComponents.ToolButton {
                    icon.name: "view-refresh"
                    onClicked: execSource.connectSource("hexa-agent widget refresh")
                    PlasmaComponents.ToolTip { text: "Refresh widgets" }
                }
            }
        }

        PlasmaExtras.SearchField {
            Layout.fillWidth: true
            visible: root.widgetItems.length > 0
            placeholderText: "Search entities…"
            onTextChanged: root.searchQuery = text
        }

        PlasmaExtras.PlaceholderMessage {
            Layout.fillWidth: true
            Layout.fillHeight: true
            visible: root.filteredItems.length === 0
            text: root.errorText.length > 0
                ? root.errorText
                : (root.widgetItems.length > 0 ? "No matching entities" : "No entities available")
            explanation: root.widgetItems.length > 0
                ? "Try a different search filter."
                : "Connect Home Assistant and enable Native widgets in HexaAgent → Settings."
        }

        QQC2.ScrollView {
            Layout.fillWidth: true
            Layout.fillHeight: true
            visible: root.filteredItems.length > 0

            ListView {
                model: root.filteredItems
                spacing: Kirigami.Units.smallSpacing
                clip: true

                delegate: RowLayout {
                    required property var modelData
                    width: ListView.view.width
                    spacing: Kirigami.Units.smallSpacing

                    ColumnLayout {
                        Layout.fillWidth: true
                        spacing: 0
                        PlasmaComponents.Label {
                            text: modelData.label
                            elide: Text.ElideRight
                            Layout.fillWidth: true
                        }
                        PlasmaComponents.Label {
                            text: modelData.entity_id
                            opacity: 0.6
                            font.pointSize: Kirigami.Theme.smallFont.pointSize
                            elide: Text.ElideRight
                            Layout.fillWidth: true
                        }
                    }

                    PlasmaComponents.Switch {
                        visible: modelData.kind === "switch"
                        checked: modelData.is_on === true
                        onToggled: root.runAction("switch", modelData.id)
                    }

                    PlasmaComponents.Button {
                        visible: modelData.kind === "button"
                        text: "Run"
                        onClicked: root.runAction("button", modelData.id)
                    }

                    PlasmaComponents.Label {
                        visible: modelData.kind === "sensor"
                        text: modelData.display_value
                        font.bold: true
                    }
                }
            }
        }
    }
}
