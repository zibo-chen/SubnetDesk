import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/common/widgets/subnet_ui.dart';
import 'package:flutter_hbb/models/platform_model.dart';

Future<void> showLanProxySettings(BuildContext context) =>
    showDialog<void>(context: context, builder: (_) => const _LanProxyDialog());

enum _ProxyMode { direct, socks5 }

class _LanProxyDialog extends StatefulWidget {
  const _LanProxyDialog();

  @override
  State<_LanProxyDialog> createState() => _LanProxyDialogState();
}

class _LanProxyDialogState extends State<_LanProxyDialog> {
  final _endpoint = TextEditingController();
  final _username = TextEditingController();
  final _password = TextEditingController();
  var _mode = _ProxyMode.direct;
  var _saving = false;
  var _hasSavedPassword = false;
  var _error = '';

  @override
  void initState() {
    super.initState();
    final settings = jsonDecode(bind.mainGetLanProxy()) as Map<String, dynamic>;
    _endpoint.text = settings['endpoint'] as String? ?? '';
    _username.text = settings['username'] as String? ?? '';
    _hasSavedPassword = _username.text.isNotEmpty;
    if (!isDesktop || _endpoint.text.isNotEmpty) {
      _mode = _ProxyMode.socks5;
    }
    _error = settings['error'] as String? ?? '';
  }

  @override
  void dispose() {
    _endpoint.dispose();
    _username.dispose();
    _password.dispose();
    super.dispose();
  }

  Future<void> _save() async {
    if (_saving) return;
    setState(() {
      _saving = true;
      _error = '';
    });
    String error;
    try {
      error = switch (_mode) {
        _ProxyMode.direct => await bind.mainSaveLanProxy(
          endpoint: '',
          username: '',
          password: '',
        ),
        _ProxyMode.socks5 => await bind.mainSaveLanProxy(
          endpoint: _endpoint.text,
          username: _username.text,
          password: _password.text,
        ),
      };
    } catch (_) {
      if (!mounted) return;
      error = subnetText(context, '无法保存代理设置', 'Could not save proxy settings');
    }
    if (!mounted) return;
    if (error.isEmpty) {
      Navigator.of(context).pop();
      return;
    }
    setState(() {
      _error = error;
      _saving = false;
    });
  }

  String _modeLabel(_ProxyMode mode) => switch (mode) {
    _ProxyMode.direct => subnetText(context, '直连', 'Direct'),
    _ProxyMode.socks5 => 'SOCKS5',
  };

  @override
  Widget build(BuildContext context) {
    return AlertDialog(
      scrollable: true,
      title: Text(
        isDesktop
            ? subnetText(context, '连接方式', 'Connection route')
            : translate('Socks5 Proxy'),
      ),
      content: SizedBox(
        width: 380,
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            if (isDesktop) ...[
              DropdownButton<_ProxyMode>(
                value: _mode,
                isExpanded: true,
                items: [
                  for (final mode in _ProxyMode.values)
                    DropdownMenuItem(
                      value: mode,
                      child: Text(_modeLabel(mode)),
                    ),
                ],
                onChanged: _saving
                    ? null
                    : (value) {
                        if (value != null) {
                          setState(() {
                            _mode = value;
                            _error = '';
                          });
                        }
                      },
              ),
              const SizedBox(height: 12),
            ],
            if (_mode == _ProxyMode.socks5) ...[
              Text(
                subnetText(
                  context,
                  '用于本机发起的新连接。清空地址可恢复直连。',
                  'Applies to new outgoing connections. Clear the address to connect directly.',
                ),
              ),
              const SizedBox(height: 12),
              TextField(
                controller: _endpoint,
                enabled: !_saving,
                autocorrect: false,
                keyboardType: TextInputType.url,
                textInputAction: TextInputAction.next,
                decoration: InputDecoration(
                  labelText: translate('Address'),
                  hintText: '192.168.1.10:1080',
                ),
              ),
              TextField(
                controller: _username,
                enabled: !_saving,
                autocorrect: false,
                textInputAction: TextInputAction.next,
                decoration: InputDecoration(labelText: translate('Username')),
              ),
              TextField(
                controller: _password,
                enabled: !_saving,
                obscureText: true,
                autocorrect: false,
                enableSuggestions: false,
                onSubmitted: (_) => _save(),
                decoration: InputDecoration(
                  labelText: translate('Password'),
                  hintText: _hasSavedPassword
                      ? subnetText(
                          context,
                          '留空以保留当前密码',
                          'Leave blank to keep the current password',
                        )
                      : null,
                ),
              ),
            ],
            if (_error.isNotEmpty)
              Padding(
                padding: const EdgeInsets.only(top: 12),
                child: Text(
                  _error,
                  style: TextStyle(color: Theme.of(context).colorScheme.error),
                ),
              ),
          ],
        ),
      ),
      actions: [
        TextButton(
          onPressed: _saving ? null : () => Navigator.of(context).pop(),
          child: Text(translate('Cancel')),
        ),
        FilledButton(
          onPressed: _saving ? null : _save,
          child: Text(translate('Save')),
        ),
      ],
    );
  }
}
