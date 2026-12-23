#!/bin/sh
set -eu
: "${PONYNOTES_PUBLISH_BROWSER_TOKEN:?Missing browser service token}"

# Filter actual destination IPs, including redirects, subresources and DNS changes.
# The only private outbound traffic allowed is Docker DNS and replies to Cloud.
iptables -P OUTPUT DROP
iptables -F OUTPUT
iptables -A OUTPUT -m conntrack --ctstate ESTABLISHED -j ACCEPT
iptables -A OUTPUT -p tcp -d 127.0.0.1 --dport 8080 -m owner --uid-owner 0 -j ACCEPT
for proto in udp tcp; do
  iptables -A OUTPUT -d 127.0.0.11 -p "$proto" -m conntrack --ctorigdstport 53 -j ACCEPT
done
for net in 0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 \
  172.16.0.0/12 192.0.0.0/24 192.0.2.0/24 192.88.99.0/24 192.168.0.0/16 \
  198.18.0.0/15 198.51.100.0/24 203.0.113.0/24 224.0.0.0/3 168.63.129.16; do
  iptables -A OUTPUT -d "$net" -j REJECT
done
iptables -A OUTPUT -p tcp -m multiport --dports 80,443 -j ACCEPT
iptables -A OUTPUT -j REJECT
[ "$(cat /proc/sys/net/ipv6/conf/all/disable_ipv6)" = 1 ]

# The browser and HTTP server never inherit the firewall setup privileges.
exec setpriv --reuid=node --regid=node --clear-groups --bounding-set=-all \
  --no-new-privs node server.mjs
