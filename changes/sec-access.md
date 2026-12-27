Security

- Wrong management keys and passkey requests are counted for the whole /64 of an IPv6 address, so changing the address within it no longer avoids the ban or the limits.
- A guess of `CK_MANAGEMENT_PASSWORD` counts toward the ban before it is compared, as a guess of `management.secret-key` does, so a burst of guesses gets no more than five tries.
- A management request without a key is still answered with 401, but no longer counts toward the ban, so a web page cannot get your address banned with requests that carry no key.
- Passkey sign-ins that nobody finishes no longer keep you from adding a passkey while you are signed in.
- Passkey sign-ins that nobody finishes no longer keep a new address from starting one: when 256 wait, the oldest one of the address with the most makes room.
- Wrong management keys are remembered for at most 10,000 addresses, so a flood from many addresses no longer uses up the memory. When all are taken, the address whose last attempt is oldest is forgotten, a banned one only when all are banned.
- When your session ends while a new passkey is being stored, the server takes the passkey back and now also ends every dashboard session, as deleting a passkey does. If it cannot store that removal, the request gets a 503 and the passkey stays stored: look at the list and delete it if it is there.
