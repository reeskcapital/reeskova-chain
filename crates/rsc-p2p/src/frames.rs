//! Bytes de voto y de certificado. No abre storage ni fabrica firmas.

use rsc_consensus::{QuorumCertificate, Vote, VotePhase};
use rsc_core::{AccountId, BlockHash, Hash, Signature};
use rsc_consensus::finality::vote_bytes;

/// Voto o certificado ya decodificado. Ninguno de los dos es un bloque final.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConsensusFrame {
    Vote(Vote),
    Certificate(QuorumCertificate),
}

pub fn encode_vote_frame(vote: &Vote) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + 64 + 57);
    out.extend_from_slice(&vote.validator.0);
    out.extend_from_slice(&vote.signature.0);
    out.extend_from_slice(&vote_bytes(vote));
    out
}

pub fn decode_vote_frame(bytes: &[u8]) -> Result<Vote, ()> {
    if bytes.len() != 32 + 64 + 57 {
        return Err(());
    }
    let validator = AccountId(bytes[0..32].try_into().map_err(|_| ())?);
    let signature = Signature(bytes[32..96].try_into().map_err(|_| ())?);
    let message = &bytes[96..];
    let phase = match message[0] {
        0 => VotePhase::Prepare,
        1 => VotePhase::PreCommit,
        2 => VotePhase::Commit,
        _ => return Err(()),
    };
    let epoch = u64::from_le_bytes(message[1..9].try_into().map_err(|_| ())?);
    let height = u64::from_le_bytes(message[9..17].try_into().map_err(|_| ())?);
    let view = u64::from_le_bytes(message[17..25].try_into().map_err(|_| ())?);
    let block_hash = BlockHash(Hash(message[25..57].try_into().map_err(|_| ())?));
    let vote = Vote {
        validator,
        epoch,
        height,
        view,
        block_hash,
        phase,
        signature,
    };
    if vote_bytes(&vote) != message {
        return Err(());
    }
    Ok(vote)
}

pub fn encode_qc_frame(qc: &QuorumCertificate) -> Result<Vec<u8>, ()> {
    let mut body = Vec::new();
    body.extend_from_slice(&qc.block_hash.0 .0);
    body.extend_from_slice(&qc.height.to_le_bytes());
    body.extend_from_slice(&qc.view.to_le_bytes());
    body.extend_from_slice(&qc.epoch.to_le_bytes());
    body.push(match qc.phase {
        VotePhase::Prepare => 0,
        VotePhase::PreCommit => 1,
        VotePhase::Commit => 2,
    });
    body.extend_from_slice(&qc.voting_power.to_le_bytes());
    let voters = u32::try_from(qc.voters.len()).map_err(|_| ())?;
    body.extend_from_slice(&voters.to_le_bytes());
    for (id, power) in &qc.voters {
        body.extend_from_slice(&id.0);
        body.extend_from_slice(&power.to_le_bytes());
    }
    let signatures = qc.signatures.to_bytes();
    let sig_len = u32::try_from(signatures.len()).map_err(|_| ())?;
    body.extend_from_slice(&sig_len.to_le_bytes());
    body.extend_from_slice(&signatures);
    let len = u32::try_from(body.len()).map_err(|_| ())?;
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&body);
    Ok(out)
}

pub fn decode_qc_frame(bytes: &[u8]) -> Result<QuorumCertificate, ()> {
    if bytes.len() < 4 {
        return Err(());
    }
    let len = u32::from_le_bytes(bytes[0..4].try_into().map_err(|_| ())?) as usize;
    if bytes.len() != 4 + len {
        return Err(());
    }
    let mut body = &bytes[4..];
    let block_hash = BlockHash(Hash(read_array(&mut body)?));
    let height = u64::from_le_bytes(read_array(&mut body)?);
    let view = u64::from_le_bytes(read_array(&mut body)?);
    let epoch = u64::from_le_bytes(read_array(&mut body)?);
    let phase = match read_array::<1>(&mut body)?[0] {
        0 => VotePhase::Prepare,
        1 => VotePhase::PreCommit,
        2 => VotePhase::Commit,
        _ => return Err(()),
    };
    let voting_power = u128::from_le_bytes(read_array(&mut body)?);
    let voters_n = u32::from_le_bytes(read_array(&mut body)?) as usize;
    let mut voters = Vec::with_capacity(voters_n);
    for _ in 0..voters_n {
        let id = AccountId(read_array(&mut body)?);
        let power = u128::from_le_bytes(read_array(&mut body)?);
        voters.push((id, power));
    }
    let sig_len = u32::from_le_bytes(read_array(&mut body)?) as usize;
    if body.len() != sig_len {
        return Err(());
    }
    let signatures = rsc_crypto::SignatureBundle::from_bytes(body).map_err(|_| ())?;
    Ok(QuorumCertificate {
        block_hash,
        height,
        view,
        phase,
        epoch,
        voters,
        voting_power,
        signatures,
    })
}

pub fn decode_consensus_frame(bytes: &[u8]) -> Result<ConsensusFrame, ()> {
    if let Ok(vote) = decode_vote_frame(bytes) {
        return Ok(ConsensusFrame::Vote(vote));
    }
    decode_qc_frame(bytes).map(ConsensusFrame::Certificate)
}

fn read_array<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], ()> {
    if bytes.len() < N {
        return Err(());
    }
    let (head, tail) = bytes.split_at(N);
    *bytes = tail;
    head.try_into().map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rsc_core::Hash;

    fn vote() -> Vote {
        Vote {
            validator: AccountId([7; 32]),
            epoch: 1,
            height: 4,
            view: 2,
            block_hash: BlockHash(Hash([9; 32])),
            phase: VotePhase::PreCommit,
            signature: Signature([3; 64]),
        }
    }

    #[test]
    fn vote_frame_roundtrip() {
        let vote = vote();
        let bytes = encode_vote_frame(&vote);
        assert_eq!(decode_vote_frame(&bytes), Ok(vote));
        assert!(decode_consensus_frame(&bytes).is_ok());
    }

    #[test]
    fn a_short_frame_is_not_a_vote() {
        assert!(decode_vote_frame(&[0; 10]).is_err());
        assert!(decode_consensus_frame(&[1, 2, 3]).is_err());
    }
}
