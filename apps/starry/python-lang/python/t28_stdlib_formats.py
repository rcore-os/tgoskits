#!/usr/bin/env python3
"""Behavioral coverage for standard-library formats not exercised elsewhere.

These scenarios complement t13 (JSON/CSV/pickle/codecs), t14 (numeric and
collections), t17 (ipaddress), t20 (zipfile CLI), and t21 (import breadth) by
testing the actual APIs for configparser, zipfile, XML, urllib parsing, and
email messages. The module is discovered by run_all.py.
"""

import configparser
import io
import sys
import zipfile
import xml.etree.ElementTree as ET
from email import message_from_string, policy
from email.message import EmailMessage
from urllib.parse import parse_qs, quote, unquote, urljoin, urlsplit

ok = True


def chk(name, cond, info=""):
    global ok
    print(("  ok " if cond else "  FAIL ") + name + ((" " + str(info)) if info else ""))
    if not cond:
        ok = False


# --- configparser ---
config = configparser.ConfigParser()
config.read_string("[demo]\nname = starry\nenabled = true\ncount = 7\n")
chk("configparser_read", config["demo"]["name"] == "starry")
chk("configparser_bool", config["demo"].getboolean("enabled") is True)
chk("configparser_int", config["demo"].getint("count") == 7)
out = io.StringIO()
config.write(out)
chk("configparser_write", "[demo]" in out.getvalue() and "name = starry" in out.getvalue())

# --- zipfile ---
payload = b"python-lang-zip-" * 32
buffer = io.BytesIO()
with zipfile.ZipFile(buffer, "w", zipfile.ZIP_DEFLATED) as archive:
    archive.writestr("nested/hello.txt", payload)
    archive.writestr("other.txt", "other")
buffer.seek(0)
with zipfile.ZipFile(buffer, "r") as archive:
    chk("zipfile_names", archive.namelist() == ["nested/hello.txt", "other.txt"])
    chk("zipfile_read", archive.read("nested/hello.txt") == payload)
    chk("zipfile_info", archive.getinfo("other.txt").file_size == 5)

# --- xml.etree ---
root = ET.fromstring("<root><item id='1'>text</item><item id='2'>more</item></root>")
items = root.findall("item")
chk("xml_findall", len(items) == 2 and items[1].attrib["id"] == "2")
chk("xml_text", items[0].text == "text")
chk("xml_serialize", ET.tostring(items[0]).decode() == '<item id="1">text</item>')

# --- urllib.parse ---
parts = urlsplit("https://example.com/a/b?x=1&y=two#frag")
chk("parse_split", parts.scheme == "https" and parts.path == "/a/b" and parts.fragment == "frag")
chk("parse_query", parse_qs(parts.query) == {"x": ["1"], "y": ["two"]})
chk("parse_quote", unquote(quote("a b/中文")) == "a b/中文")
chk("parse_urljoin", urljoin("https://example.com/a/b", "../c") == "https://example.com/c")

# --- email.message ---
message = EmailMessage()
message["Subject"] = "StarryOS"
message["From"] = "sender@example.com"
message["To"] = "receiver@example.com"
message.set_content("hello from python-lang")
serialized = message.as_string()
parsed = message_from_string(serialized, policy=policy.default)
chk("email_headers", "Subject: StarryOS" in serialized and "hello from python-lang" in serialized)
chk("email_body", message.get_content().strip() == "hello from python-lang")
chk("email_from", message["From"] == "sender@example.com")
chk("email_parse_subject", parsed["Subject"] == "StarryOS")
chk("email_parse_body", parsed.get_content().strip() == "hello from python-lang")

print("PY_STDLIB_FORMATS_OK" if ok else "PY_STDLIB_FORMATS_FAIL")
sys.exit(0 if ok else 1)
