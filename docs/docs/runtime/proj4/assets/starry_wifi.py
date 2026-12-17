"""Connect wlan0 to WPA2-Personal through the StarryOS WEXT ABI.

Run on the board, not Windows. Passwords and derived keys are never printed.
"""
import argparse
import hashlib
from pathlib import Path
import re

# Use --prompt for a one-time connection or --ssid to select a saved profile.
CONFIG_PATH = "/etc/wpa_supplicant.conf"


def value_bytes(value):
    """Decode quoted UTF-8/escaped bytes, or an unquoted hexadecimal value."""
    if not value.startswith('"'):
        return bytes.fromhex(value)
    output = bytearray()
    text = value[1:-1]
    i = 0
    escapes = {'\\': b'\\', '"': b'"', 'n': b'\n', 'r': b'\r', 't': b'\t', 'e': b'\x1b'}
    while i < len(text):
        if text[i] != '\\':
            output.extend(text[i].encode('utf-8'))
        else:
            i += 1
            if i >= len(text):
                raise ValueError('Invalid quoted Wi-Fi value')
            if text[i] == 'x':
                if not re.fullmatch('[0-9a-fA-F]{2}', text[i+1:i+3]):
                    raise ValueError('Invalid Wi-Fi hexadecimal escape')
                output.append(int(text[i+1:i+3], 16))
                i += 2
            elif text[i] in escapes:
                output.extend(escapes[text[i]])
            else:
                raise ValueError('Unsupported Wi-Fi escape')
        i += 1
    return bytes(output)


def select_profile(text, ssid=None):
    """Select an enabled WPA2-PSK profile without exposing its credentials."""
    profiles = []
    pattern = r'^\s*network\s*=\s*\{\s*(?:#.*)?$([\s\S]*?)^\s*\}\s*(?:#.*)?$'
    for body in re.findall(pattern, text, re.M):
        fields = dict(re.findall(r'^\s*(\w+)\s*=\s*("(?:\\.|[^"\\])*"|[^#\s]+)\s*(?:#.*)?$', body, re.M))
        if fields.get('disabled', '0') == '1' or not {'ssid', 'psk'} <= fields.keys():
            continue
        if fields.get('key_mgmt', 'WPA-PSK') != 'WPA-PSK':
            continue
        try:
            name = value_bytes(fields['ssid'])
        except ValueError:
            raise ValueError('Invalid saved SSID encoding') from None
        if ssid is None or name == ssid.encode('utf-8'):
            profiles.append((name, fields['psk']))
    if not profiles:
        raise ValueError('No matching enabled WPA2-PSK profile; save it in Linux first')
    if len(profiles) != 1:
        raise ValueError('Multiple profiles match; specify --ssid or remove duplicate entries')
    name, secret = profiles[0]
    if not 1 <= len(name) <= 32:
        raise ValueError('SSID must contain 1 to 32 bytes')
    try:
        if secret.startswith('"'):
            password = value_bytes(secret)
            if not 8 <= len(password) <= 63:
                raise ValueError()
            pmk = hashlib.pbkdf2_hmac('sha1', password, name, 4096, 32)
        else:
            if not re.fullmatch('[0-9a-fA-F]{64}', secret):
                raise ValueError()
            pmk = bytes.fromhex(secret)
    except ValueError:
        raise ValueError('Invalid saved WPA2 passphrase or 64-digit PSK') from None
    return name, pmk


def connect(ssid_bytes, pmk):
    # Keep the verified WEXT layout; this is not wpa_supplicant's control API.
    import ctypes
    import fcntl
    import socket
    import struct
    iface = b'wlan0'.ljust(16, b'\0')
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
        fcntl.ioctl(sock.fileno(), 0x8b06, iface + struct.pack('I', 2) + bytes(12))
        ssid_buffer = ctypes.create_string_buffer(ssid_bytes)
        request = iface + struct.pack('QHH4x', ctypes.addressof(ssid_buffer), len(ssid_bytes), 1)
        fcntl.ioctl(sock.fileno(), 0x8b1a, request)
        key_buffer = ctypes.create_string_buffer(bytes(36) + struct.pack('HH', 4, 32) + pmk)
        try:
            request = iface + struct.pack('QHH4x', ctypes.addressof(key_buffer), 72, 0)
            fcntl.ioctl(sock.fileno(), 0x8b34, request)
            fcntl.ioctl(sock.fileno(), 0x8b00, iface + bytes(16))
        finally:
            ctypes.memset(ctypes.addressof(key_buffer), 0, ctypes.sizeof(key_buffer))


def prompt_profile():
    import getpass
    import warnings

    name = input('SSID: ').encode('utf-8')
    if not 1 <= len(name) <= 32:
        raise ValueError('Invalid SSID length')
    with warnings.catch_warnings():
        # Abort if the serial terminal cannot disable echo.
        warnings.simplefilter('error', getpass.GetPassWarning)
        try:
            password = getpass.getpass('WPA2 password: ').encode('utf-8')
        except getpass.GetPassWarning:
            raise ValueError('Cannot disable terminal echo') from None
    if not 8 <= len(password) <= 63:
        raise ValueError('Invalid passphrase length')
    return name, hashlib.pbkdf2_hmac('sha1', password, name, 4096, 32)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group()
    source.add_argument('--ssid', help='exact saved network name')
    source.add_argument('--prompt', action='store_true', help='enter network details without saving')
    parser.add_argument('--config', default=CONFIG_PATH, help='saved wpa_supplicant configuration path')
    parser.add_argument('--check', action='store_true', help='validate the profile only; do not connect')
    args = parser.parse_args(argv)
    try:
        if args.prompt:
            ssid_bytes, pmk = prompt_profile()
        else:
            ssid_bytes, pmk = select_profile(Path(args.config).read_text(encoding='utf-8'), args.ssid)
    except (OSError, UnicodeError, ValueError, EOFError):
        if args.prompt:
            parser.error('Check terminal echo control, SSID (1-32 bytes) and password (8-63 bytes)')
        parser.error('Profile unavailable or invalid; check --config, enabled WPA2-PSK entries and --ssid')
    if args.check:
        print('WIFI_PROFILE_OK')
        return
    connect(ssid_bytes, pmk)
    print('SAVED_WPA2_WEXT_ACCEPTED')


if __name__ == '__main__':
    main()
