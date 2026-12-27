Security

- The mDNS advertiser and `cooker discover` ignore packets from sources that are not on a network of an allowed interface.
- The advertiser sends at most one reply per query packet and none to a packet with more than 32 questions.
- The advertiser multicasts a record at most once per second, counting its announcements.
- A query from a port other than 5353 now gets a short unicast reply instead of a multicast one.
