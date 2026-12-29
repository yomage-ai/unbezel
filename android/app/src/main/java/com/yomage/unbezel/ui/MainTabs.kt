package com.yomage.unbezel.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.DesktopWindows
import androidx.compose.material.icons.rounded.Inbox
import androidx.compose.material.icons.rounded.Layers
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.NavigationRailItemDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.yomage.unbezel.MainActivity

/** The desktop's workspaces, in the same order and with the same names. */
enum class MainTab(val index: Int, val label: String, val icon: ImageVector) {
    DEVICES(MainActivity.TAB_DEVICES, "工作空间", Icons.Rounded.DesktopWindows),
    TABLE(MainActivity.TAB_TABLE, "共享茶几", Icons.Rounded.Layers),
    TRANSFERS(MainActivity.TAB_TRANSFERS, "传输记录", Icons.Rounded.Inbox),
}

@Composable
internal fun MainTabBar(
    active: MainTab,
    badges: Map<MainTab, Int>,
    onPaper: Boolean,
    onSelect: (MainTab) -> Unit,
) {
    Surface(color = if (onPaper) TablePaper.bar else UnbezelColors.cardSurface) {
        HorizontalDivider(color = if (onPaper) TablePaper.edge else UnbezelColors.border)
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .navigationBarsPadding()
                .padding(horizontal = 12.dp, vertical = 8.dp)
                .selectableGroup(),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            MainTab.entries.forEach { tab ->
                val selected = tab == active
                val color = if (selected) Color.White else UnbezelColors.muted
                Row(
                    modifier = Modifier
                        .weight(1f)
                        .clip(RoundedCornerShape(14.dp))
                        .background(if (selected) UnbezelColors.cobalt else Color.Transparent)
                        .selectable(selected = selected, role = Role.Tab, onClick = { onSelect(tab) })
                        .heightIn(min = 48.dp)
                        .padding(horizontal = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp, Alignment.CenterHorizontally),
                ) {
                    TabIcon(tab, count = if (selected) 0 else badges[tab] ?: 0, tint = color)
                    Text(
                        text = tab.label,
                        style = MaterialTheme.typography.labelLarge.copy(fontWeight = FontWeight.SemiBold),
                        color = color,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}

@Composable
internal fun MainTabRail(active: MainTab?, badges: Map<MainTab, Int>, onSelect: (MainTab) -> Unit) {
    NavigationRail(containerColor = UnbezelColors.cardSurface) {
        MainTab.entries.forEach { tab ->
            val selected = tab == active
            NavigationRailItem(
                selected = selected,
                onClick = { onSelect(tab) },
                icon = {
                    TabIcon(
                        tab = tab,
                        count = if (selected) 0 else badges[tab] ?: 0,
                        tint = if (selected) Color.White else UnbezelColors.muted,
                    )
                },
                label = { Text(tab.label, maxLines = 1) },
                colors = NavigationRailItemDefaults.colors(
                    selectedTextColor = UnbezelColors.cobalt,
                    unselectedTextColor = UnbezelColors.muted,
                    indicatorColor = UnbezelColors.cobalt,
                ),
            )
        }
    }
}

@Composable
private fun TabIcon(tab: MainTab, count: Int, tint: Color) {
    BadgedBox(
        badge = {
            if (count > 0) {
                Badge(containerColor = UnbezelColors.cobalt, contentColor = Color.White) {
                    Text(if (count > 99) "99+" else "$count")
                }
            }
        },
    ) {
        Icon(tab.icon, contentDescription = null, tint = tint, modifier = Modifier.size(20.dp))
    }
}
