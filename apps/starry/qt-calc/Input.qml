import QtQuick
import QtQuick.Window

Window {
    id: window
    visible: true
    visibility: Window.FullScreen
    width: 1024
    height: 768
    color: "#142337"
    title: "StarryOS Input Lab"
    property string lhs: ""
    property string rhs: ""
    property bool multiply: false
    property string answer: ""

    function appendDigit(key) {
        if (multiply) rhs = (rhs + key).slice(0, 6)
        else lhs = (lhs + key).slice(0, 6)
    }
    function press(key, source) {
        console.log("QT_INPUT " + source + " " + key)
        if (key === "C") {
            lhs = ""; rhs = ""; multiply = false; answer = ""
        } else if (key === "×" && lhs) {
            multiply = true
        } else if (key === "=" && lhs && rhs) {
            answer = String(Number(lhs) * Number(rhs))
            console.log("QT_RESULT " + lhs + " * " + rhs + " = " + answer)
        } else if (/^[0-9]$/.test(key)) {
            appendDigit(key)
        }
    }
    Item {
        focus: true
        anchors.fill: parent
        Keys.onPressed: event => {
            if (event.isAutoRepeat) return
            if (event.key === Qt.Key_Return || event.key === Qt.Key_Enter)
                window.press("=", "keyboard")
            else if (event.key >= Qt.Key_0 && event.key <= Qt.Key_9)
                window.press(String(event.key - Qt.Key_0), "keyboard")
            else console.log("QT_IGNORED " + event.key)
        }
        Text {
            x: 64; y: 48
            text: "STARRY OS    /    QT INPUT LAB"
            font.pixelSize: 23; font.letterSpacing: 3
            color: "#7ae4c4"
        }
        Text {
            x: 64; y: 110; width: parent.width - 128
            horizontalAlignment: Text.AlignRight
            text: (window.lhs || "0") + (window.multiply ? " × " + window.rhs : "")
                  + (window.answer ? " = " + window.answer : "")
            color: "#f1f7ff"; font.pixelSize: 72
        }
        Grid {
            x: 64; y: 260; columns: 4; spacing: 16
            Repeater {
                model: ["7","8","9","×","4","5","6","C","1","2","3","0"]
                Rectangle {
                    width: 212; height: 132; radius: 16
                    color: mouse.pressed ? "#31877b" : index % 4 === 3 ? "#286157" : "#233d56"
                    Text { anchors.centerIn: parent; text: modelData; color: "white"; font.pixelSize: 45 }
                    MouseArea { id: mouse; anchors.fill: parent; onClicked: window.press(modelData, "mouse") }
                }
            }
        }
    }
    onFrameSwapped: if (!announced) { announced = true; console.log("QT_CALC_INTERACTIVE_READY") }
    property bool announced: false
}
