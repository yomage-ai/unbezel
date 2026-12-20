package com.yomage.unbezel

import android.graphics.Typeface
import android.view.Gravity
import android.view.View
import android.widget.LinearLayout
import android.widget.PopupMenu
import android.widget.TextView
import androidx.core.content.ContextCompat
import com.google.android.material.button.MaterialButton
import com.google.android.material.dialog.MaterialAlertDialogBuilder

internal class PersonalDevicesCard(private val box: LinearLayout) {
    private val context = box.context
    private val devices = PersonalDevices
    private fun px(dp: Int) = (dp * context.resources.displayMetrics.density).toInt()
    private fun label(value: String, title: Boolean = false) = TextView(context).apply {
        text = value
        textSize = if (title) 16f else 14f
        setTextColor(ContextCompat.getColor(context, if (title) R.color.unbezel_ink else R.color.unbezel_muted))
        if (title) setTypeface(null, Typeface.BOLD)
        setPadding(0, px(4), 0, px(4))
    }
    private fun action(value: String, run: () -> Unit) = MaterialButton(
        context, null, com.google.android.material.R.attr.borderlessButtonStyle
    ).apply {
        text = value
        minHeight = px(48)
        setOnClickListener { run() }
    }

    fun render() {
        box.removeAllViews()
        box.addView(label("我的设备", true))
        if (devices.joined) {
            box.addView(label(devices.count))
            devices.updates?.let { report ->
                box.addView(action(report.getString("summary") + "  ›") {
                    val targets = report.getJSONArray("targets")
                    val dialog = MaterialAlertDialogBuilder(context)
                        .setTitle("设备更新")
                        .setMessage(report.getString("details"))
                        .setNegativeButton("关闭", null)
                    if (targets.length() > 0) {
                        dialog.setPositiveButton("更新 ${targets.length()} 台设备") { _, _ ->
                            devices.command("install_updates", "targets" to targets)
                        }
                    }
                    dialog.show()
                })
            }
        }
        box.addView(label("本机配对码  ${UnbezelState.fingerprint.ifEmpty { "生成中…" }}"))
        val invitation = devices.pending
        when {
            devices.blocked -> {
                box.addView(label("名册未能保存，已暂停连接。"))
                box.addView(action("重新保存") { devices.command("retry") })
            }
            invitation != null -> {
                box.addView(label("「${invitation.name}」请求加入我的设备", true))
                box.addView(label("请核对对方配对码  ${invitation.code}\n加入后将同步剪贴板，可互传文件并使用支持的画面和键鼠功能。请仅添加自己的设备。"))
                val row = LinearLayout(context)
                row.addView(action("拒绝") { devices.command("respond", "token" to invitation.token, "accept" to false) })
                row.addView(action("加入我的设备") { devices.command("respond", "token" to invitation.token, "accept" to true) })
                box.addView(row)
            }
            devices.pairing -> box.addView(label("等待另一台设备确认…"))
            !devices.joined -> box.addView(label("在同一局域网打开 Unbezel，从附近设备中选择自己的设备。"))
        }
        for (device in devices.members) {
            val row = LinearLayout(context).apply { gravity = Gravity.CENTER_VERTICAL }
            val details = LinearLayout(context).apply {
                orientation = LinearLayout.VERTICAL
                addView(label(device.name, true))
                addView(label("${device.state} · ${device.code}"))
            }
            row.addView(details, LinearLayout.LayoutParams(0, LinearLayout.LayoutParams.WRAP_CONTENT, 1f))
            row.addView(action("管理") { menu(device, row) }.apply { contentDescription = "管理${device.name}" })
            box.addView(row)
        }
        if (devices.remaining > 0) box.addView(label("还有 ${devices.remaining} 台设备待同步"))
        if (devices.joined) box.addView(action("本机退出个人空间") {
            MaterialAlertDialogBuilder(context)
                .setTitle("本机退出个人空间？")
                .setMessage("本机将停止同步。其他设备仍可互联，重新加入需要配对。")
                .setNegativeButton("取消", null)
                .setPositiveButton("退出") { _, _ -> devices.command("leave") }.show()
        })
    }

    private fun menu(device: PersonalMember, anchor: View) {
        PopupMenu(context, anchor, Gravity.END).apply {
            menu.add(if (device.paused) "恢复连接" else "暂停连接").setOnMenuItemClickListener {
                devices.command("pause", "fingerprint" to device.fingerprint, "paused" to !device.paused)
            }
            menu.add("移除设备").setOnMenuItemClickListener {
                MaterialAlertDialogBuilder(context)
                    .setTitle("移除「${device.name}」？")
                    .setMessage("所有个人设备都将停止与它同步。离线设备会在重连后收到变更，再次加入需要重新配对。")
                    .setNegativeButton("取消", null)
                    .setPositiveButton("移除") { _, _ -> devices.command("remove", "fingerprint" to device.fingerprint) }
                    .show()
                true
            }
            show()
        }
    }

    fun confirm(peer: DiscoveredDesktopPeer) {
        val dialog = MaterialAlertDialogBuilder(context)
            .setTitle("加入我的设备？")
            .setMessage("请在「${peer.name}」上核对配对码 ${peer.fingerprint}。加入后将同步剪贴板，可互传文件并使用支持的画面和键鼠功能。请仅添加自己的设备。")
            .setNegativeButton("取消", null)
            .setPositiveButton("加入我的设备") { _, _ ->
                val found = UnbezelState.snapshotPeers().any {
                    it.id == peer.id && it.addr == peer.addr && it.fingerprint == peer.fingerprint
                }
                if (found) {
                    devices.command("pair", "code" to peer.fingerprint, "addr" to peer.addr)
                } else {
                    UnbezelState.emitNotice("warn", "附近设备已变化，请重新选择并核对配对码")
                }
            }
        dialog.show()
    }

    fun target(view: TextView, route: String?, title: String, select: (String) -> Unit) {
        val online = devices.online
        val name = online.firstOrNull { it.route == route }?.label
        view.text = if (online.isEmpty()) "暂无在线设备" else "${name ?: title}  ▾"
        view.minHeight = px(48)
        view.gravity = Gravity.CENTER_VERTICAL
        view.setOnClickListener {
            MaterialAlertDialogBuilder(context).setTitle(title)
                .setItems(online.map { it.label }.toTypedArray()) { _, index ->
                    val choice = online[index].route
                    if (choice != null && devices.online.any { it.route == choice }) {
                        select(choice)
                        UnbezelState.notifyChanged()
                    } else UnbezelState.emitNotice("warn", "设备已离线，请重新选择")
                }.setNegativeButton("取消", null).show()
        }
        view.isEnabled = online.isNotEmpty()
    }
}
