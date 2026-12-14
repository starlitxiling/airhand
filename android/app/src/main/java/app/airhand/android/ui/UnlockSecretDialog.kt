package app.airhand.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Visibility
import androidx.compose.material.icons.outlined.VisibilityOff
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import app.airhand.android.R

/**
 * 手机端加密锁屏凭据配置对话框：
 * * 显式禁用输入法联想/纠错 (`autoCorrectEnabled = false`, `KeyboardType.Password`)，防第三方键盘记忆密码；
 * * 保存时立即转为 [CharArray] 交给 [app.airhand.android.data.UnlockVault] 加密并清零，绝不回显明文。
 */
@Composable
fun UnlockSecretDialog(
    hostTitle: String,
    hasSecret: Boolean,
    autoUnlock: Boolean,
    onToggleAutoUnlock: (Boolean) -> Unit,
    onSave: (CharArray) -> Boolean,
    onDelete: () -> Unit,
    onDismiss: () -> Unit,
) {
    var password by remember { mutableStateOf("") }
    var reveal by remember { mutableStateOf(false) }
    var failed by remember { mutableStateOf(false) }

    fun submit() {
        if (password.isEmpty()) return
        val chars = password.toCharArray()
        password = ""
        val ok = try {
            onSave(chars)
        } finally {
            chars.fill('\u0000')
        }
        if (ok) onDismiss() else failed = true
    }

    AlertDialog(
        onDismissRequest = {
            password = ""
            onDismiss()
        },
        modifier = Modifier
            .padding(horizontal = 24.dp, vertical = 16.dp)
            .widthIn(max = 460.dp)
            .fillMaxWidth(),
        properties = DialogProperties(usePlatformDefaultWidth = false),
        title = {
            Text(
                text = stringResource(R.string.unlock_dialog_title, hostTitle),
                style = MaterialTheme.typography.titleMedium,
                maxLines = 2,
                overflow = TextOverflow.Ellipsis,
            )
        },
        text = {
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(
                    stringResource(R.string.unlock_security_note),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
                if (hasSecret) {
                    Text(
                        stringResource(R.string.unlock_saved_badge),
                        style = MaterialTheme.typography.labelMedium,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
                OutlinedTextField(
                    value = password,
                    onValueChange = {
                        password = it
                        if (failed) failed = false
                    },
                    label = { Text(stringResource(R.string.unlock_input_label)) },
                    placeholder = { Text(stringResource(R.string.unlock_input_placeholder)) },
                    singleLine = true,
                    isError = failed,
                    visualTransformation = if (reveal) VisualTransformation.None else PasswordVisualTransformation(),
                    keyboardOptions = KeyboardOptions(
                        keyboardType = KeyboardType.Password,
                        autoCorrectEnabled = false,
                        imeAction = ImeAction.Done,
                    ),
                    keyboardActions = KeyboardActions(onDone = { submit() }),
                    trailingIcon = {
                        IconButton(onClick = { reveal = !reveal }) {
                            Icon(
                                if (reveal) Icons.Outlined.VisibilityOff else Icons.Outlined.Visibility,
                                contentDescription = null,
                            )
                        }
                    },
                    modifier = Modifier.fillMaxWidth(),
                )
                if (failed) {
                    Text(
                        stringResource(R.string.unlock_save_failed),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                Row(
                    Modifier.fillMaxWidth(),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.SpaceBetween,
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(stringResource(R.string.unlock_auto_label), style = MaterialTheme.typography.bodyMedium)
                        Text(
                            stringResource(R.string.unlock_auto_hint),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    Spacer(Modifier.width(12.dp))
                    Switch(checked = autoUnlock, onCheckedChange = onToggleAutoUnlock)
                }
            }
        },
        confirmButton = {
            TextButton(enabled = password.isNotEmpty(), onClick = { submit() }) {
                Text(stringResource(R.string.unlock_save))
            }
        },
        dismissButton = {
            Row {
                if (hasSecret) {
                    TextButton(onClick = {
                        password = ""
                        onDelete()
                        onDismiss()
                    }) {
                        Text(stringResource(R.string.unlock_delete), color = MaterialTheme.colorScheme.error)
                    }
                }
                TextButton(onClick = {
                    password = ""
                    onDismiss()
                }) {
                    Text(stringResource(R.string.cancel))
                }
            }
        },
    )
}
