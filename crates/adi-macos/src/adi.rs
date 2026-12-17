// SPDX-License-Identifier: GPL-2.0-only
// Wire operations adapted from os-findmy-e macOS-ADI-emulator/adi.py.
use crate::{Error, Runtime};
use anisette::protocol::{
    ADI_ERR_NOT_PROVISIONED, MAX_FIELD_BYTES, OP_CANCEL_PROVISIONING, OP_FINISH_PROVISIONING,
    OP_GET_ROUTING, OP_IS_PROVISIONED, OP_REQUEST_OTP, OP_SET_ROUTING, OP_START_PROVISIONING,
    valid_adi_fields,
};

fn u32_be(input: &mut &[u8]) -> Result<u32, Error> {
    let (word, rest) = input.split_first_chunk().ok_or("truncated ADI response")?;
    *input = rest;
    Ok(u32::from_be_bytes(*word))
}
fn vector(input: &mut &[u8]) -> Result<Vec<u8>, Error> {
    let size = u32_be(input)? as usize;
    let bytes = input.split_off(..size).ok_or("truncated ADI response")?;
    Ok(bytes.to_vec())
}
fn frame(code: u32, prefix: &[u8], fields: &[&[u8]]) -> Result<Vec<u8>, Error> {
    if !valid_adi_fields(fields) {
        return Err("invalid ADI input size".into());
    }
    let size = prefix.len() + fields.iter().map(|f| 4 + f.len()).sum::<usize>();
    if size > 128 * 1024 {
        return Err("ADI request too large".into());
    }
    let mut request = Vec::with_capacity(12 + size);
    request.extend_from_slice([1, code, 1].map(u32::to_be_bytes).as_flattened());
    request.extend_from_slice(prefix);
    for field in fields {
        request.extend((field.len() as u32).to_be_bytes());
        request.extend_from_slice(field);
    }
    Ok(request)
}
impl Runtime {
    fn request(&mut self, code: u32, prefix: &[u8], fields: &[&[u8]]) -> Result<Vec<u8>, Error> {
        let mut reply = self.exchange(frame(code, prefix, fields)?)?;
        let status = i32::from_be_bytes(*reply.first_chunk().ok_or("short ADI reply")?);
        if status != 0 {
            return Err(Error::Adi(status));
        }
        reply.drain(..4);
        Ok(reply)
    }
    /// Checks whether the selected device has completed provisioning.
    ///
    /// # Errors
    /// Returns an error if ADI reports an unexpected status or emulation fails.
    pub fn is_machine_provisioned(&mut self, dsid: i64) -> Result<bool, Error> {
        match self.request(OP_IS_PROVISIONED, &dsid.to_be_bytes(), &[]) {
            Ok(_) => Ok(true),
            Err(Error::Adi(ADI_ERR_NOT_PROVISIONED)) => Ok(false),
            Err(e) => Err(e),
        }
    }
    /// Starts native provisioning and returns CPIM with its pending session handle.
    ///
    /// # Errors
    /// Returns an error for empty or oversized SPIM, rejected ADI requests, invalid replies, or failed emulation.
    pub fn start_provisioning(&mut self, dsid: i64, spim: &[u8]) -> Result<(Vec<u8>, u32), Error> {
        let bytes = self.request(OP_START_PROVISIONING, &dsid.to_be_bytes(), &[spim])?;
        let mut input = bytes.as_slice();
        let cpim = vector(&mut input)?;
        let session = u32_be(&mut input)?;
        if cpim.is_empty() || cpim.len() > MAX_FIELD_BYTES || !input.is_empty() {
            let _ = self.cancel_provisioning(session);
            return Err(Error::Execution("invalid CPIM response"));
        }
        Ok((cpim, session))
    }
    /// Completes the pending session using Apple provisioning data.
    ///
    /// # Errors
    /// Returns an error for empty or oversized data, rejected ADI requests, or failed emulation.
    pub fn finish_provisioning(
        &mut self,
        session: u32,
        ptm: &[u8],
        tk: &[u8],
    ) -> Result<(), Error> {
        self.request(OP_FINISH_PROVISIONING, &session.to_be_bytes(), &[ptm, tk])?;
        Ok(())
    }
    /// Cancels a pending native provisioning session.
    ///
    /// # Errors
    /// Returns an error if ADI rejects the handle or emulation fails.
    pub fn cancel_provisioning(&mut self, session: u32) -> Result<(), Error> {
        self.request(OP_CANCEL_PROVISIONING, &session.to_be_bytes(), &[])?;
        Ok(())
    }
    /// Stores a nonzero routing value in the native backend.
    ///
    /// # Errors
    /// Returns an error for zero routing, a rejected ADI request, or failed emulation.
    pub fn set_routing(&mut self, dsid: i64, routing: u64) -> Result<(), Error> {
        if routing == 0 {
            return Err(Error::Execution("routing must not be zero"));
        }
        let pair = [dsid.to_be_bytes(), routing.to_be_bytes()];
        self.request(OP_SET_ROUTING, pair.as_flattened(), &[])?;
        Ok(())
    }
    /// Reads the routing value stored by the native backend.
    ///
    /// # Errors
    /// Returns an error if the dispatcher is unavailable, ADI rejects the request, the reply is invalid, or emulation fails.
    pub fn routing(&mut self, dsid: i64) -> Result<u64, Error> {
        let bytes = self.request(OP_GET_ROUTING, &dsid.to_be_bytes(), &[])?;
        let word = bytes.try_into().map_err(|_| "invalid routing response")?;
        Ok(u64::from_be_bytes(word))
    }
    /// Returns raw machine identifier and OTP. Callers must not log these bytes.
    ///
    /// # Errors
    /// Returns an error if ADI rejects the request, the reply is invalid, or emulation fails.
    pub fn request_otp(&mut self, dsid: i64) -> Result<(Vec<u8>, Vec<u8>), Error> {
        let bytes = self.request(OP_REQUEST_OTP, &dsid.to_be_bytes(), &[])?;
        let mut input = bytes.as_slice();
        let mid = vector(&mut input)?;
        let otp = vector(&mut input)?;
        if mid.is_empty() || otp.is_empty() || !input.is_empty() {
            return Err(Error::Execution("invalid OTP response"));
        }
        Ok((mid, otp))
    }
}
#[cfg(test)]
mod tests {
    use super::{Error, MAX_FIELD_BYTES, OP_FINISH_PROVISIONING, frame, vector};

    #[test]
    fn binary_vectors_reject_truncation_and_oversize() {
        assert!(vector(&mut &b""[..]).is_err());
        assert!(vector(&mut &b"\0\0\0\x05a"[..]).is_err());
        assert!(vector(&mut &b"\xff\xff\xff\xff"[..]).is_err());
        assert_eq!(vector(&mut &b"\0\0\0\x05hello"[..]).unwrap(), b"hello");
        assert!(frame(1, &[], &[&vec![0; MAX_FIELD_BYTES + 1]]).is_err());
        assert!(matches!(
            frame(OP_FINISH_PROVISIONING, &[0; 4], &[b"valid", b""]),
            Err(Error::Execution("invalid ADI input size"))
        ));
    }

    #[test]
    fn finish_frame_counts_session_and_length_words_toward_the_body_limit() {
        let id = 5u32.to_be_bytes();
        let field = vec![0; MAX_FIELD_BYTES];
        let request = frame(OP_FINISH_PROVISIONING, &id, &[&field, &field[12..]]).unwrap();
        assert_eq!(request.len(), 12 + 128 * 1024);
        assert_eq!(
            &request[..20],
            b"\0\0\0\x01\x0b\x2b\x31\x96\0\0\0\x01\0\0\0\x05\0\x01\0\0"
        );
        assert!(matches!(
            frame(OP_FINISH_PROVISIONING, &id, &[&field, &field[11..]]),
            Err(Error::Execution("ADI request too large"))
        ));
    }
}
