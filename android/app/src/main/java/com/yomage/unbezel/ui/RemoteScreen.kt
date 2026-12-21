package com.yomage.unbezel.ui

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ArrowDownward
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.WarningAmber
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.RemoteScreenshotFrame

@Composable
fun RemoteScreen(
    snapshot: MobileUiSnapshot,
    screenshot: RemoteScreenshotFrame?,
) {
    val remote = snapshot.remote
    var rightClickMode by remember { mutableStateOf(false) }
    var textInput by remember { mutableStateOf("") }

    val confirmedFrame = screenshot?.takeIf {
        remote.interactive &&
            remote.frameSeq > 0L &&
            it.route == remote.viewTarget &&
            it.frameSeq == remote.frameSeq
    }
    val canInteract = confirmedFrame != null

    LaunchedEffect(remote.viewTarget) {
        textInput = ""
    }

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(UnbezelColors.canvasBg),
        contentPadding = PaddingValues(16.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        item(key = "remote_header") {
            UnbezelCard {
                DeviceTargetPickerRow(
                    label = "查看设备",
                    selectedRoute = remote.viewTarget,
                    selectedLabel = remote.viewTargetLabel,
                    onlineTargets = snapshot.personal.onlineTargets,
                    dialogTitle = "选择查看设备",
                    onSelect = { route -> MobileActions.selectViewTarget(route) },
                )

                Row(
                    modifier = Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Text(
                        text = remote.accessHint,
                        style = MaterialTheme.typography.bodySmall,
                        color = UnbezelColors.muted,
                        modifier = Modifier.weight(1f),
                    )
                    Button(
                        onClick = { MobileActions.requestScreenshot() },
                        enabled = remote.canPreview && !remote.isLoading,
                        shape = RoundedCornerShape(10.dp),
                    ) {
                        if (remote.isLoading) {
                            CircularProgressIndicator(
                                modifier = Modifier.size(16.dp),
                                strokeWidth = 2.dp,
                                color = MaterialTheme.colorScheme.onPrimary,
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("刷新中…")
                        } else {
                            Icon(
                                imageVector = Icons.Rounded.Refresh,
                                contentDescription = null,
                                modifier = Modifier.size(18.dp),
                            )
                            Spacer(modifier = Modifier.width(6.dp))
                            Text("刷新画面")
                        }
                    }
                }

                if (!remote.viewOnly) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = "轻点触发右键点击（关闭为左键）",
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.muted,
                            modifier = Modifier.weight(1f),
                        )
                        Switch(
                            checked = rightClickMode,
                            onCheckedChange = { rightClickMode = it },
                            enabled = canInteract,
                        )
                    }
                }
            }
        }

        item(key = "remote_surface") {
            UnbezelCard {
                if (!remote.error.isNullOrBlank()) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(6.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.WarningAmber,
                            contentDescription = null,
                            tint = UnbezelColors.warnText,
                            modifier = Modifier.size(16.dp),
                        )
                        Text(
                            text = remote.error,
                            style = MaterialTheme.typography.bodySmall,
                            color = UnbezelColors.warnText,
                        )
                    }
                }

                val displayFrame = screenshot?.takeIf { it.route == remote.viewTarget }
                val imageBitmap = remember(displayFrame) { displayFrame?.bitmap?.asImageBitmap() }
                if (imageBitmap != null && displayFrame != null) {
                    val bmp = displayFrame.bitmap
                    val aspect = (bmp.width.toFloat() / bmp.height.coerceAtLeast(1).toFloat())
                        .coerceAtLeast(0.4f)
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .aspectRatio(aspect)
                            .clip(RoundedCornerShape(12.dp))
                            .border(1.dp, UnbezelColors.border, RoundedCornerShape(12.dp))
                            .pointerInput(confirmedFrame, rightClickMode) {
                                detectTapGestures { offset ->
                                    val active = confirmedFrame ?: return@detectTapGestures
                                    if (size.width <= 0 || size.height <= 0) return@detectTapGestures
                                    val nx = (offset.x / size.width.toFloat()).coerceIn(0f, 1f)
                                    val ny = (offset.y / size.height.toFloat()).coerceIn(0f, 1f)
                                    MobileActions.remoteClick(
                                        expectedRoute = active.route,
                                        frameSeq = active.frameSeq,
                                        normalizedX = nx,
                                        normalizedY = ny,
                                        button = if (rightClickMode) 1 else 0,
                                        count = 1,
                                    )
                                }
                            },
                    ) {
                        Image(
                            bitmap = imageBitmap,
                            contentDescription = "远端设备画面",
                            contentScale = ContentScale.Fit,
                            modifier = Modifier.fillMaxSize(),
                        )
                    }
                } else {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .height(220.dp)
                            .clip(RoundedCornerShape(12.dp))
                            .background(UnbezelColors.cardAlt),
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.Center,
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.DesktopWindows,
                            contentDescription = null,
                            tint = UnbezelColors.muted,
                            modifier = Modifier.size(40.dp),
                        )
                        Spacer(modifier = Modifier.height(10.dp))
                        Text(
                            text = "点击「刷新画面」查看所选设备的屏幕",
                            style = MaterialTheme.typography.bodyMedium,
                            color = UnbezelColors.muted,
                        )
                    }
                }
            }
        }

        if (!remote.viewOnly) {
            item(key = "remote_controls") {
                UnbezelCard {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Icon(
                            imageVector = Icons.Rounded.Keyboard,
                            contentDescription = null,
                            tint = UnbezelColors.cobalt,
                            modifier = Modifier.size(20.dp),
                        )
                        Spacer(modifier = Modifier.width(8.dp))
                        Text(
                            text = "远端滚轮与键盘输入",
                            style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                            color = UnbezelColors.ink,
                        )
                    }

                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        OutlinedButton(
                            onClick = {
                                val active = confirmedFrame ?: return@OutlinedButton
                                MobileActions.remoteScroll(active.route, active.frameSeq, dx = 0f, dy = 5f)
                            },
                            enabled = canInteract,
                            modifier = Modifier
                                .weight(1f)
                                .heightIn(min = 44.dp),
                            shape = RoundedCornerShape(10.dp),
                        ) {
                            Icon(Icons.Rounded.ArrowUpward, contentDescription = null, modifier = Modifier.size(16.dp))
                            Spacer(modifier = Modifier.width(4.dp))
                            Text("向上滚动")
                        }
                        OutlinedButton(
                            onClick = {
                                val active = confirmedFrame ?: return@OutlinedButton
                                MobileActions.remoteScroll(active.route, active.frameSeq, dx = 0f, dy = -5f)
                            },
                            enabled = canInteract,
                            modifier = Modifier
                                .weight(1f)
                                .heightIn(min = 44.dp),
                            shape = RoundedCornerShape(10.dp),
                        ) {
                            Icon(Icons.Rounded.ArrowDownward, contentDescription = null, modifier = Modifier.size(16.dp))
                            Spacer(modifier = Modifier.width(4.dp))
                            Text("向下滚动")
                        }
                    }

                    val sendText = {
                        val active = confirmedFrame
                        if (active != null && textInput.isNotEmpty()) {
                            val payload = textInput
                            textInput = ""
                            MobileActions.remoteTypeText(active.route, active.frameSeq, payload)
                        }
                    }

                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        OutlinedTextField(
                            value = textInput,
                            onValueChange = { textInput = it },
                            enabled = canInteract,
                            placeholder = { Text("输入文本发送到目标设备…") },
                            singleLine = true,
                            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
                            keyboardActions = KeyboardActions(onSend = { sendText() }),
                            shape = RoundedCornerShape(10.dp),
                            modifier = Modifier.weight(1f),
                        )
                        Button(
                            onClick = { sendText() },
                            enabled = canInteract && textInput.isNotEmpty(),
                            shape = RoundedCornerShape(10.dp),
                            modifier = Modifier.heightIn(min = 48.dp),
                        ) {
                            Text("发送")
                        }
                    }
                }
            }
        }
    }
}
