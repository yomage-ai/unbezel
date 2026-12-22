package com.yomage.unbezel.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.CoffeeTableUiSnapshot
import com.yomage.unbezel.TableCircleUi

@Composable
fun ShareToTableSheet(
    table: CoffeeTableUiSnapshot,
    summary: String,
    copying: Boolean,
    onDismiss: () -> Unit,
    onOpenApp: () -> Unit,
    onShare: (TableCircleUi) -> Unit,
) {
    var chosen by remember { mutableStateOf<String?>(null) }
    val target = table.circles.firstOrNull { it.id == (chosen ?: table.activeCircleId) }

    Box(
        modifier = Modifier
            .fillMaxSize()
            .background(Color.Black.copy(alpha = 0.4f))
            .clickable(
                interactionSource = remember { MutableInteractionSource() },
                indication = null,
                onClick = onDismiss,
            ),
        contentAlignment = Alignment.BottomCenter,
    ) {
        Surface(
            shape = RoundedCornerShape(topStart = 20.dp, topEnd = 20.dp),
            color = UnbezelColors.cardSurface,
            modifier = Modifier
                .widthIn(max = 560.dp)
                .fillMaxWidth()
                // Taps inside the sheet must not reach the dismissing backdrop.
                .clickable(
                    interactionSource = remember { MutableInteractionSource() },
                    indication = null,
                    onClick = {},
                ),
        ) {
            Column(
                modifier = Modifier
                    .navigationBarsPadding()
                    .padding(20.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Text(
                    text = "放到共享茶几",
                    style = MaterialTheme.typography.titleMedium.copy(fontWeight = FontWeight.SemiBold),
                    color = UnbezelColors.ink,
                )
                Text(
                    text = summary,
                    style = MaterialTheme.typography.bodySmall,
                    color = UnbezelColors.muted,
                    maxLines = 2,
                    overflow = TextOverflow.Ellipsis,
                )
                when {
                    !table.loaded -> Row(
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(10.dp),
                    ) {
                        CircularProgressIndicator(modifier = Modifier.size(20.dp), strokeWidth = 2.dp)
                        Text("正在读取茶几…", style = MaterialTheme.typography.bodyMedium, color = UnbezelColors.muted)
                    }
                    table.circles.isEmpty() -> Text(
                        text = "还没有茶几。先在 Unbezel 新建一张，再回来分享。",
                        style = MaterialTheme.typography.bodyMedium,
                        color = UnbezelColors.ink,
                    )
                    else -> Column(
                        modifier = Modifier
                            .heightIn(max = 280.dp)
                            .verticalScroll(rememberScrollState()),
                    ) {
                        table.circles.forEach { circle ->
                            val selected = circle.id == target?.id
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(min = 48.dp)
                                    .clip(RoundedCornerShape(10.dp))
                                    .selectable(
                                        selected = selected,
                                        enabled = !copying,
                                        role = Role.RadioButton,
                                        onClick = { chosen = circle.id },
                                    ),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                RadioButton(selected = selected, onClick = null, modifier = Modifier.padding(12.dp))
                                Text(
                                    text = circle.title,
                                    style = MaterialTheme.typography.bodyLarge,
                                    color = UnbezelColors.ink,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    TextButton(onClick = onDismiss, enabled = !copying) { Text("取消") }
                    if (table.loaded && table.circles.isEmpty()) {
                        Button(onClick = onOpenApp) { Text("打开 Unbezel") }
                    } else {
                        Button(
                            onClick = { target?.let(onShare) },
                            enabled = table.loaded && target != null && !copying,
                        ) { Text(if (copying) "正在读取…" else "放到茶几") }
                    }
                }
            }
        }
    }
}
