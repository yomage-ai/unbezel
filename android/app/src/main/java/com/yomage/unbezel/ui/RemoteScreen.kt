package com.yomage.unbezel.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.ArrowBack
import androidx.compose.material.icons.rounded.ArrowDownward
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.Mouse
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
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
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.MobileActions
import com.yomage.unbezel.MobileUiSnapshot
import com.yomage.unbezel.RemoteScreenshotFrame

/** Screen of the device chosen on the devices page. */
@Composable
fun RemoteScreen(
    snapshot: MobileUiSnapshot,
    screenshot: RemoteScreenshotFrame?,
    onBack: () -> Unit,
) {
    val remote = snapshot.remote
    var rightClickMode by remember { mutableStateOf(false) }
    var typing by remember { mutableStateOf(false) }
    var textInput by remember { mutableStateOf("") }

    val confirmedFrame = screenshot?.takeIf {
        remote.interactive &&
            remote.frameSeq > 0L &&
            it.route == remote.viewTarget &&
            it.frameSeq == remote.frameSeq
    }
    val canInteract = confirmedFrame != null
    val displayFrame = screenshot?.takeIf { it.route == remote.viewTarget }

    LaunchedEffect(remote.viewTarget) {
        textInput = ""
        typing = false
    }

    val scroll: (Float) -> Unit = { dy ->
        confirmedFrame?.let { MobileActions.remoteScroll(it.route, it.frameSeq, dx = 0f, dy = dy) }
    }
    val sendText: () -> Unit = {
        if (confirmedFrame != null && textInput.isNotEmpty()) {
            val payload = textInput
            textInput = ""
            MobileActions.remoteTypeText(confirmedFrame.route, confirmedFrame.frameSeq, payload)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(StageColors.background)
            .imePadding(),
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = 56.dp)
                .padding(horizontal = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            IconButton(onClick = onBack) {
                Icon(Icons.AutoMirrored.Rounded.ArrowBack, contentDescription = "返回", tint = StageColors.text)
            }
            Column(modifier = Modifier.weight(1f).padding(horizontal = 4.dp)) {
                Text(
                    text = if (remote.canPreview) remote.viewTargetLabel else "设备画面",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = StageColors.text,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = when {
                        !remote.canPreview -> "设备已断开"
                        remote.isLoading -> "正在读取画面…"
                        canInteract -> "可操作"
                        displayFrame != null -> "仅查看"
                        else -> "尚未读取画面"
                    },
                    style = MaterialTheme.typography.bodySmall,
                    color = if (canInteract) StageColors.ok else StageColors.muted,
                )
            }
            IconButton(
                onClick = { MobileActions.requestScreenshot() },
                enabled = remote.canPreview && !remote.isLoading,
            ) {
                if (remote.isLoading) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(20.dp),
                        strokeWidth = 2.dp,
                        color = StageColors.text,
                    )
                } else {
                    Icon(
                        imageVector = Icons.Rounded.Refresh,
                        contentDescription = "刷新画面",
                        tint = if (remote.canPreview) StageColors.text else StageColors.muted,
                    )
                }
            }
        }

        Box(
            modifier = Modifier.weight(1f).fillMaxWidth().padding(horizontal = 10.dp),
            contentAlignment = Alignment.Center,
        ) {
            val imageBitmap = remember(displayFrame) { displayFrame?.bitmap?.asImageBitmap() }
            if (imageBitmap != null) {
                // The box has the picture's own shape, so a tap maps straight to the remote screen.
                Box(
                    modifier = Modifier
                        .aspectRatio(imageBitmap.width.toFloat() / imageBitmap.height.coerceAtLeast(1))
                        .clip(RoundedCornerShape(8.dp))
                        .pointerInput(confirmedFrame, rightClickMode) {
                            detectTapGestures { offset ->
                                val active = confirmedFrame ?: return@detectTapGestures
                                if (size.width <= 0 || size.height <= 0) return@detectTapGestures
                                MobileActions.remoteClick(
                                    expectedRoute = active.route,
                                    frameSeq = active.frameSeq,
                                    normalizedX = (offset.x / size.width.toFloat()).coerceIn(0f, 1f),
                                    normalizedY = (offset.y / size.height.toFloat()).coerceIn(0f, 1f),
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
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    Icon(
                        imageVector = Icons.Rounded.DesktopWindows,
                        contentDescription = null,
                        tint = StageColors.muted,
                        modifier = Modifier.size(40.dp),
                    )
                    Text(
                        text = when {
                            !remote.canPreview -> "设备已断开，请返回重新选择"
                            remote.isLoading -> "正在读取画面…"
                            else -> "点右上角刷新，重新读取画面"
                        },
                        style = MaterialTheme.typography.bodyMedium,
                        color = StageColors.muted,
                        textAlign = TextAlign.Center,
                    )
                }
            }
        }

        val error = remote.error
        Text(
            text = if (error.isNullOrBlank()) remote.accessHint else error,
            style = MaterialTheme.typography.bodySmall,
            color = if (error.isNullOrBlank()) StageColors.muted else StageColors.warn,
            textAlign = TextAlign.Center,
            modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 10.dp),
        )

        if (!remote.viewOnly) {
            if (typing) {
                TextRow(
                    text = textInput,
                    enabled = canInteract,
                    onChange = { textInput = it },
                    onSend = sendText,
                )
            }
            Row(
                modifier = Modifier.fillMaxWidth().padding(start = 14.dp, end = 14.dp, bottom = 14.dp),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                val each = Modifier.weight(1f)
                StageButton("上滚", Icons.Rounded.ArrowUpward, each, enabled = canInteract) { scroll(5f) }
                StageButton("下滚", Icons.Rounded.ArrowDownward, each, enabled = canInteract) { scroll(-5f) }
                StageButton("右键", Icons.Rounded.Mouse, each, enabled = canInteract, on = rightClickMode) {
                    rightClickMode = !rightClickMode
                }
                StageButton("键盘", Icons.Rounded.Keyboard, each, enabled = canInteract || typing, on = typing) {
                    typing = !typing
                }
            }
        }
    }
}

@Composable
private fun TextRow(text: String, enabled: Boolean, onChange: (String) -> Unit, onSend: () -> Unit) {
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    Row(
        modifier = Modifier.fillMaxWidth().padding(start = 14.dp, end = 14.dp, bottom = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        OutlinedTextField(
            value = text,
            onValueChange = onChange,
            placeholder = { Text("输入文字，发送到这台设备") },
            singleLine = true,
            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Send),
            keyboardActions = KeyboardActions(onSend = { onSend() }),
            shape = RoundedCornerShape(10.dp),
            colors = OutlinedTextFieldDefaults.colors(
                focusedTextColor = StageColors.text,
                unfocusedTextColor = StageColors.text,
                cursorColor = StageColors.text,
                focusedContainerColor = StageColors.control,
                unfocusedContainerColor = StageColors.control,
                focusedBorderColor = UnbezelColors.cobalt,
                unfocusedBorderColor = StageColors.controlBorder,
                focusedPlaceholderColor = StageColors.muted,
                unfocusedPlaceholderColor = StageColors.muted,
            ),
            modifier = Modifier.weight(1f).focusRequester(focus),
        )
        Button(
            onClick = onSend,
            enabled = enabled && text.isNotEmpty(),
            shape = RoundedCornerShape(10.dp),
            modifier = Modifier.heightIn(min = 48.dp),
            colors = ButtonDefaults.buttonColors(
                disabledContainerColor = StageColors.control,
                disabledContentColor = StageColors.muted,
            ),
        ) { Text("发送") }
    }
}

/** [on] marks a mode that is currently active. */
@Composable
private fun StageButton(
    label: String,
    icon: ImageVector,
    modifier: Modifier,
    enabled: Boolean,
    on: Boolean = false,
    onClick: () -> Unit,
) {
    Button(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(10.dp),
        border = BorderStroke(1.dp, if (on) UnbezelColors.cobalt else StageColors.controlBorder),
        contentPadding = PaddingValues(horizontal = 6.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = if (on) UnbezelColors.cobalt else StageColors.control,
            contentColor = StageColors.text,
            disabledContainerColor = StageColors.control.copy(alpha = 0.6f),
            disabledContentColor = StageColors.muted,
        ),
        modifier = modifier.heightIn(min = 48.dp).semantics { selected = on },
    ) {
        Icon(icon, contentDescription = null, modifier = Modifier.padding(end = 5.dp).size(18.dp))
        Text(label, fontWeight = FontWeight.SemiBold, maxLines = 1)
    }
}
